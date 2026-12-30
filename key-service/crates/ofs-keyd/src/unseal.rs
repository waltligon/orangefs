//! Root-key unseal.  The file backend is DEV-ONLY.

use std::path::Path;
use zeroize::Zeroize;

pub trait Unseal: Send + Sync {
    fn root_key(&self) -> Result<[u8; 32], String>;
    fn label(&self) -> &'static str;
}

/// DEV-ONLY: reads 32 raw bytes or 64 hex digits from a mode-restricted file.
pub struct FileUnseal {
    path: std::path::PathBuf,
}

impl FileUnseal {
    pub fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl Unseal for FileUnseal {
    fn root_key(&self) -> Result<[u8; 32], String> {
        load_key_file(&self.path)
    }
    fn label(&self) -> &'static str {
        "file-dev-only"
    }
}

pub fn load_key_file(path: &Path) -> Result<[u8; 32], String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(format!(
                "root key file {} is accessible by group/other (mode {:o})",
                path.display(),
                mode
            ));
        }
    }
    let mut raw = std::fs::read(path).map_err(|e| e.to_string())?;
    let key = parse_key(&raw)?;
    raw.zeroize();
    Ok(key)
}

fn parse_key(raw: &[u8]) -> Result<[u8; 32], String> {
    if raw.len() == 32 {
        let mut k = [0u8; 32];
        k.copy_from_slice(raw);
        return Ok(k);
    }
    let hex: String = raw
        .iter()
        .copied()
        .filter(|c| !c.is_ascii_whitespace())
        .map(|c| c as char)
        .collect();
    if hex.len() != 64 {
        return Err("root key must be 32 raw bytes or 64 hex digits".into());
    }
    let mut k = [0u8; 32];
    for i in 0..32 {
        k[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).map_err(|e| e.to_string())?;
    }
    Ok(k)
}
