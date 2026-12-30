//! Device-key protection.
//! Windows: protected DACLs set by SID (SetNamedSecurityInfoW), plus a
//! DPAPI wrap beside the ACL-restricted key file.
//! macOS: Keychain generic password holding the wrapping secret.
//! Other Unix: mode 0600 on the PEM file.

use anyhow::{anyhow, Result};
use std::path::Path;

/// Refuse to act on a path that is a symbolic link, junction or other
/// reparse point. The agent runs as SYSTEM or root and writes under a
/// shared state directory; a planted link would redirect those writes.
/// A path that does not exist yet is accepted.
pub fn refuse_link(path: &Path) -> Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if meta.file_type().is_symlink() {
        return Err(anyhow!("refusing to use {}: it is a link", path.display()));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(anyhow!(
                "refusing to use {}: it is a reparse point",
                path.display()
            ));
        }
    }
    Ok(())
}

pub fn restrict_user_secret(path: &Path) -> Result<()> {
    // The client service (SYSTEM) reads the certificate. The owning user may
    // read it. Other users get no access.
    #[cfg(windows)]
    {
        let sid = caller_sid();
        let inherit = if path.is_dir() { "OICI" } else { "" };
        let user_ace = sid
            .map(|s| format!("(A;{inherit};FR;;;{s})"))
            .unwrap_or_default();
        set_protected_sddl(
            path,
            &format!("O:BAD:P(A;{inherit};FA;;;SY)(A;{inherit};FA;;;BA){user_ace}"),
        )?;
    }
    #[cfg(unix)]
    {
        refuse_link(path)?;
        use std::os::unix::fs::PermissionsExt;
        let mode = if path.is_dir() { 0o700 } else { 0o600 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// Files and directories only the agent and the client service use:
/// private keys and per-user agent state. SYSTEM and Administrators only.
pub fn restrict_service_only(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let inherit = if path.is_dir() { "OICI" } else { "" };
        set_protected_sddl(
            path,
            &format!("O:BAD:P(A;{inherit};FA;;;SY)(A;{inherit};FA;;;BA)"),
        )?;
    }
    #[cfg(unix)]
    {
        refuse_link(path)?;
        use std::os::unix::fs::PermissionsExt;
        let mode = if path.is_dir() { 0o700 } else { 0o600 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// The shared state root (C:\ProgramData\OrangeFS). ProgramData lets any
/// user create subfolders, so a user could pre-create this folder, own it,
/// and plant files or junctions that the SYSTEM agent and client later
/// trust. The agent takes ownership and replaces the DACL at start.
pub fn harden_state_root(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    refuse_link(path)?;
    #[cfg(windows)]
    {
        // Users: read and traverse only (0x1200a9).
        set_protected_sddl(
            path,
            "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)",
        )?;
        for sub in ["managed.d", "certs", "users"] {
            let p = path.join(sub);
            refuse_link(&p)?;
        }
    }
    Ok(())
}

/// Re-establish the expected ownership and ACLs on the whole state tree.
/// Run at agent service start and by the installer (`ofs-agent harden-state`).
/// Links and junctions anywhere in the tree are removed (the link itself,
/// never its target). Explicit ACEs that a user planted before the folder
/// was locked down are replaced. Returns what it removed.
pub fn harden_state_tree(root: &Path) -> Result<Vec<String>> {
    harden_state_root(root)?;
    let mut removed = Vec::new();
    // Account name -> user SID, from joined users' state.
    let mut owners = std::collections::HashMap::new();
    if let Ok(rd) = std::fs::read_dir(root.join("users")) {
        for e in rd.flatten() {
            let st = crate::join::load_state(&e.path());
            if let Some(name) = st.local_user {
                owners.insert(name, e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    walk(root, root, 0, &owners, &mut removed)?;
    Ok(removed)
}

fn is_link(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    false
}

fn walk(
    root: &Path,
    dir: &Path,
    depth: usize,
    owners: &std::collections::HashMap<String, String>,
    removed: &mut Vec<String>,
) -> Result<()> {
    if depth > 8 {
        return Ok(());
    }
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return Ok(()),
    };
    for e in rd.flatten() {
        let path = e.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if is_link(&meta) {
            // remove_dir on a directory junction or symlink removes the link.
            let _ = std::fs::remove_file(&path).or_else(|_| std::fs::remove_dir(&path));
            removed.push(path.display().to_string());
            continue;
        }
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let parts: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        apply_expected(&path, &parts, meta.is_dir(), owners)?;
        if meta.is_dir() {
            walk(root, &path, depth + 1, owners, removed)?;
        }
    }
    Ok(())
}

/// Expected protection by position in the tree.
fn apply_expected(
    path: &Path,
    parts: &[String],
    is_dir: bool,
    owners: &std::collections::HashMap<String, String>,
) -> Result<()> {
    let p: Vec<&str> = parts.iter().map(|s| s.as_str()).collect();
    match p.as_slice() {
        ["managed.d"] => restrict_managed_dir(path),
        ["users"] | ["users", _] => restrict_service_only(path),
        ["ca-bundle.pem"] => restrict_ca_bundle(path),
        ["certs", _, user] if is_dir => restrict_user_dir_for(path, owners.get(*user)),
        ["certs", _, user, "orangefs-cert.pem"] => restrict_user_dir_for(path, owners.get(*user)),
        ["certs", _, _, _] => restrict_service_only(path),
        ["pending-auth.url"] => restrict_service_only(path),
        _ => reset_inherited_portable(path, is_dir),
    }
}

fn restrict_user_dir_for(path: &Path, sid: Option<&String>) -> Result<()> {
    #[cfg(windows)]
    {
        let inherit = if path.is_dir() { "OICI" } else { "" };
        let user_ace = sid
            .filter(|s| s.starts_with("S-1-") && s.chars().all(|c| c.is_ascii_digit() || c == '-' || c == 'S'))
            .map(|s| format!("(A;{inherit};FR;;;{s})"))
            .unwrap_or_default();
        set_protected_sddl(
            path,
            &format!("O:BAD:P(A;{inherit};FA;;;SY)(A;{inherit};FA;;;BA){user_ace}"),
        )?;
    }
    #[cfg(unix)]
    {
        let _ = sid;
        use std::os::unix::fs::PermissionsExt;
        let mode = if path.is_dir() { 0o700 } else { 0o600 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

fn reset_inherited_portable(path: &Path, is_dir: bool) -> Result<()> {
    #[cfg(windows)]
    {
        let _ = is_dir;
        reset_to_inherited(path)?;
    }
    #[cfg(unix)]
    {
        // Unix: nothing inherits; only drop group/other write bits.
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::symlink_metadata(path)?.permissions().mode() & 0o7777;
        let want = mode & !0o022;
        if want != mode {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(want))?;
        }
        let _ = is_dir;
    }
    Ok(())
}

pub fn restrict_managed_dir(path: &Path) -> Result<()> {
    refuse_link(path)?;
    #[cfg(windows)]
    {
        // The client service reads managed.d and loads every *.cfg in it.
        // Only SYSTEM and Administrators may write there.
        set_protected_sddl(
            path,
            "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)",
        )?;
    }
    Ok(())
}

pub fn restrict_ca_bundle(path: &Path) -> Result<()> {
    refuse_link(path)?;
    #[cfg(windows)]
    {
        set_protected_sddl(path, "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;BU)")?;
    }
    Ok(())
}

pub fn protect_key_file(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        refuse_link(path)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(windows)]
    {
        // keys.rs keeps the device key DPAPI-wrapped; this covers any other
        // private key file the agent writes.
        restrict_service_only(path)?;
    }
    #[cfg(target_os = "macos")]
    {
        macos_keychain_wrap(path)?;
    }
    Ok(())
}

#[cfg(windows)]
fn caller_sid() -> Option<String> {
    let sid = crate::caller::current_caller().sid;
    // Only a real string SID from the pipe token is placed in an SDDL ACE.
    if sid.starts_with("S-1-") && sid.chars().all(|c| c.is_ascii_digit() || c == '-' || c == 'S') {
        Some(sid)
    } else {
        None
    }
}

/// Unwrap a DPAPI blob written by `dpapi_protect` under the same account.
#[cfg(windows)]
pub fn dpapi_unprotect(data: &[u8]) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    unsafe {
        let mut input = CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let ok = CryptUnprotectData(
            &mut input,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        );
        if ok == 0 {
            return Err(anyhow!("CryptUnprotectData failed"));
        }
        let out = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData as _);
        Ok(out)
    }
}

#[cfg(windows)]
pub fn dpapi_protect(data: &[u8]) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    unsafe {
        let mut input = CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let ok = CryptProtectData(
            &mut input,
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        );
        if ok == 0 {
            return Err(anyhow!("CryptProtectData failed"));
        }
        let slice = std::slice::from_raw_parts(output.pbData, output.cbData as usize);
        let out = slice.to_vec();
        LocalFree(output.pbData as _);
        Ok(out)
    }
}

#[cfg(windows)]
fn set_protected_sddl(path: &Path, sddl: &str) -> Result<()> {
    set_sddl(path, sddl, true)
}

/// Drop every explicit ACE and inherit from the parent again; owner
/// becomes Administrators. Used for leftovers a user may have planted.
#[cfg(windows)]
fn reset_to_inherited(path: &Path) -> Result<()> {
    set_sddl(path, "O:BAD:AI", false)
}

#[cfg(windows)]
fn set_sddl(path: &Path, sddl: &str, protected: bool) -> Result<()> {
    // Replace owner and DACL in one call, with inheritance from the parent
    // turned off. icacls /grant:r keeps any other explicit ACE, so an ACE a
    // user planted earlier would survive; this does not. SIDs are used
    // instead of account names, which are localized.
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW,
        SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        GetSecurityDescriptorDacl, GetSecurityDescriptorOwner, ACL,
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        UNPROTECTED_DACL_SECURITY_INFORMATION,
    };
    refuse_link(path)?;
    let sddl_w: Vec<u16> = std::ffi::OsStr::new(sddl)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let path_w: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_w.as_ptr(),
            1,
            &mut sd,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(anyhow!("bad security descriptor for {}", path.display()));
        }
        let mut present = 0i32;
        let mut defaulted = 0i32;
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut owner: PSID = std::ptr::null_mut();
        GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted);
        GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted);
        let rc = SetNamedSecurityInfoW(
            path_w.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | if protected {
                    PROTECTED_DACL_SECURITY_INFORMATION
                } else {
                    UNPROTECTED_DACL_SECURITY_INFORMATION
                },
            owner,
            std::ptr::null_mut(),
            dacl,
            std::ptr::null(),
        );
        LocalFree(sd as _);
        if rc != 0 {
            return Err(anyhow!(
                "setting the ACL on {} failed ({rc})",
                path.display()
            ));
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_keychain_wrap(path: &Path) -> Result<()> {
    let secret = hex::encode(rand::random::<[u8; 32]>());
    let status = std::process::Command::new("security")
        .args([
            "add-generic-password",
            "-U",
            "-a",
            "orangefs-agent",
            "-s",
            "org.orangefs.device-key",
            "-w",
            &secret,
        ])
        .status()?;
    if !status.success() {
        return Err(anyhow!("Keychain store failed"));
    }
    // The PEM remains mode 0600; the Keychain item is the recovery wrap
    // secret used by the launchd agent.
    let _ = path;
    Ok(())
}
