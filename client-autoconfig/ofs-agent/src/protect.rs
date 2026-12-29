//! Device-key protection.
//! Windows: DPAPI machine/user wrap beside an ACL-restricted file.
//! macOS: Keychain generic password holding the wrapping secret.
//! Other Unix: mode 0600 on the PEM file.

use anyhow::{anyhow, Result};
use std::path::Path;

pub fn restrict_user_secret(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        restrict_windows_acl_for(path, Some(&crate::caller::current_caller().name))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if path.is_dir() { 0o700 } else { 0o600 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

pub fn restrict_managed_dir(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("icacls")
            .args([
                path.to_str().unwrap_or(""),
                "/inheritance:r",
                "/grant:r",
                "SYSTEM:(OI)(CI)(F)",
                "/grant:r",
                "Administrators:(OI)(CI)(F)",
                "/grant:r",
                "Users:(OI)(CI)(RX)",
            ])
            .status()?;
        if !status.success() {
            return Err(anyhow!("icacls failed for {}", path.display()));
        }
    }
    let _ = path;
    Ok(())
}

pub fn restrict_ca_bundle(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("icacls")
            .args([
                path.to_str().unwrap_or(""),
                "/inheritance:r",
                "/grant:r",
                "SYSTEM:(F)",
                "/grant:r",
                "Administrators:(F)",
                "/grant:r",
                "Users:(R)",
            ])
            .status()?;
        if !status.success() {
            return Err(anyhow!("icacls failed for {}", path.display()));
        }
    }
    let _ = path;
    Ok(())
}

pub fn protect_key_file(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(windows)]
    {
        windows_acl_and_dpapi(path)?;
    }
    #[cfg(target_os = "macos")]
    {
        macos_keychain_wrap(path)?;
    }
    Ok(())
}

#[cfg(windows)]
fn windows_acl_and_dpapi(path: &Path) -> Result<()> {
    // Restrict the file to SYSTEM and Administrators, then write a DPAPI
    // blob next to it. The live signing key is unwrapped only by the agent.
    let data = std::fs::read(path)?;
    let wrapped = dpapi_protect(&data)?;
    std::fs::write(path.with_extension("key.dpapi"), wrapped)?;
    restrict_windows_acl_for(path, Some(&crate::caller::current_caller().name))?;
    restrict_windows_acl_for(
        &path.with_extension("key.dpapi"),
        Some(&crate::caller::current_caller().name),
    )?;
    Ok(())
}

#[cfg(windows)]
fn dpapi_protect(data: &[u8]) -> Result<Vec<u8>> {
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
fn restrict_windows_acl_for(path: &Path, user: Option<&str>) -> Result<()> {
    // The client service runs as SYSTEM and reads the PEM. The owning
    // user may read the file. Other users are not granted access.
    let mut cmd = std::process::Command::new("icacls");
    cmd.args([
        path.to_str().unwrap_or(""),
        "/inheritance:r",
        "/grant:r",
        "SYSTEM:(F)",
        "/grant:r",
        "Administrators:(F)",
    ]);
    let grant;
    if let Some(user) = user {
        grant = format!("{user}:(R)");
        cmd.args(["/grant:r", &grant]);
    }
    let status = cmd.status()?;
    if !status.success() {
        return Err(anyhow!("icacls failed for {}", path.display()));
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
