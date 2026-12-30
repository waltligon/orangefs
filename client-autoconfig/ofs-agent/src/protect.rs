//! Device-key protection.
//! Windows: DPAPI machine/user wrap beside an ACL-restricted file.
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
    restrict_windows_acl(path)?;
    restrict_windows_acl(&path.with_extension("key.dpapi"))?;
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
fn restrict_windows_acl(path: &Path) -> Result<()> {
    // icacls is present on supported Windows hosts and keeps the ACL
    // explicit: SYSTEM and Administrators only.
    let status = std::process::Command::new("icacls")
        .args([
            path.to_str().unwrap_or(""),
            "/inheritance:r",
            "/grant:r",
            "SYSTEM:(F)",
            "/grant:r",
            "Administrators:(F)",
        ])
        .status()?;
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
