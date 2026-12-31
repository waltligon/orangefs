//! Root-key unseal backends: TPM 2.0 sealed object, separate-media file,
//! and DEV-ONLY software file fallback.

use std::path::{Path, PathBuf};
use std::process::Command;
use zeroize::Zeroize;

pub trait Unseal: Send + Sync {
    fn root_key(&self) -> Result<[u8; 32], String>;
    fn label(&self) -> &'static str;
    fn is_software_fallback(&self) -> bool {
        false
    }
}

/// DEV-ONLY: reads 32 raw bytes or 64 hex digits from a mode-restricted file.
pub struct FileUnseal {
    path: PathBuf,
    separate_media: bool,
}

impl FileUnseal {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            separate_media: false,
        }
    }

    pub fn separate_media(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            separate_media: true,
        }
    }
}

impl Unseal for FileUnseal {
    fn root_key(&self) -> Result<[u8; 32], String> {
        load_key_file(&self.path)
    }
    fn label(&self) -> &'static str {
        if self.separate_media {
            "separate-media-file"
        } else {
            "file-dev-only"
        }
    }
    fn is_software_fallback(&self) -> bool {
        !self.separate_media
    }
}

/// TPM 2.0 sealed root-key unseal backend using `tpm2-tools`.
///
/// The 32-byte root key is sealed to the TPM's owner-hierarchy ECC storage
/// primary key (and optionally bound to a PCR policy).  The `.pub` and `.priv`
/// blobs on disk are useless without the specific TPM chip.
pub struct Tpm2Unseal {
    pub_path: PathBuf,
    priv_path: PathBuf,
    tcti: Option<String>,
    pcr_list: Option<String>,
}

impl Tpm2Unseal {
    pub fn new(
        pub_path: PathBuf,
        priv_path: PathBuf,
        tcti: Option<String>,
        pcr_list: Option<String>,
    ) -> Self {
        Self {
            pub_path,
            priv_path,
            tcti,
            pcr_list,
        }
    }

    fn run_tpm(&self, bin: &str, args: &[&str]) -> Result<Vec<u8>, String> {
        run_tpm_cmd(bin, args, self.tcti.as_deref())
    }
}

impl Unseal for Tpm2Unseal {
    fn root_key(&self) -> Result<[u8; 32], String> {
        if !self.pub_path.exists() || !self.priv_path.exists() {
            return Err(format!(
                "TPM sealed root key blobs missing ({}, {}); run --seal-root-tpm first",
                self.pub_path.display(),
                self.priv_path.display()
            ));
        }
        let tmp = TempTpmDir::new("ofs-unseal")?;
        let primary = tmp.path.join("primary.ctx");
        let seal_ctx = tmp.path.join("seal.ctx");
        let out_key = tmp.path.join("root.raw");

        let _ = self.run_tpm("tpm2_flushcontext", &["-t", "-Q"]);
        self.run_tpm(
            "tpm2_createprimary",
            &["-C", "o", "-g", "sha256", "-G", "ecc", "-c", primary.to_str().unwrap(), "-Q"],
        )?;
        let _ = self.run_tpm("tpm2_flushcontext", &["-t", "-Q"]);
        let load_res = self.run_tpm(
            "tpm2_load",
            &[
                "-C",
                primary.to_str().unwrap(),
                "-u",
                self.pub_path.to_str().unwrap(),
                "-r",
                self.priv_path.to_str().unwrap(),
                "-c",
                seal_ctx.to_str().unwrap(),
                "-Q",
            ],
        );
        if let Err(e) = load_res {
            let _ = self.run_tpm("tpm2_flushcontext", &["-t", "-Q"]);
            return Err(e);
        }

        let _ = self.run_tpm("tpm2_flushcontext", &["-t", "-Q"]);
        let unseal_res = if let Some(pcrs) = &self.pcr_list {
            let sess = tmp.path.join("session.ctx");
            self.run_tpm("tpm2_startauthsession", &["--policy-session", "-S", sess.to_str().unwrap(), "-Q"])?;
            self.run_tpm("tpm2_policypcr", &["-S", sess.to_str().unwrap(), "-l", pcrs, "-Q"])?;
            let r = self.run_tpm(
                "tpm2_unseal",
                &[
                    "-c",
                    seal_ctx.to_str().unwrap(),
                    "-p",
                    &format!("session:{}", sess.to_str().unwrap()),
                    "-o",
                    out_key.to_str().unwrap(),
                    "-Q",
                ],
            );
            let _ = self.run_tpm("tpm2_flushcontext", &[sess.to_str().unwrap(), "-Q"]);
            r
        } else {
            self.run_tpm(
                "tpm2_unseal",
                &["-c", seal_ctx.to_str().unwrap(), "-o", out_key.to_str().unwrap(), "-Q"],
            )
        };
        let _ = self.run_tpm("tpm2_flushcontext", &["-t", "-Q"]);
        unseal_res?;

        let mut raw = std::fs::read(&out_key).map_err(|e| format!("read unsealed key: {e}"))?;
        // Zeroize and delete temp file immediately.
        let _ = std::fs::write(&out_key, vec![0u8; raw.len()]);
        let _ = std::fs::remove_file(&out_key);
        let key = parse_key(&raw);
        raw.zeroize();
        key
    }

    fn label(&self) -> &'static str {
        "tpm2"
    }
}

/// Seal a 32-byte root key into the TPM, writing `pub_path` and `priv_path`.
pub fn seal_root_key_to_tpm(
    root: &[u8; 32],
    pub_path: &Path,
    priv_path: &Path,
    tcti: Option<&str>,
    pcr_list: Option<&str>,
) -> Result<(), String> {
    let tmp = TempTpmDir::new("ofs-seal")?;
    let primary = tmp.path.join("primary.ctx");
    let raw_in = tmp.path.join("root.in");
    std::fs::write(&raw_in, root).map_err(|e| format!("write temp root: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&raw_in, std::fs::Permissions::from_mode(0o600));
    }

    let _ = run_tpm_cmd("tpm2_flushcontext", &["-t", "-Q"], tcti);
    run_tpm_cmd(
        "tpm2_createprimary",
        &["-C", "o", "-g", "sha256", "-G", "ecc", "-c", primary.to_str().unwrap(), "-Q"],
        tcti,
    )?;

    let res = if let Some(pcrs) = pcr_list {
        let policy = tmp.path.join("pcr.policy");
        let sess = tmp.path.join("trial.ctx");
        run_tpm_cmd("tpm2_startauthsession", &["-S", sess.to_str().unwrap(), "-Q"], tcti)?;
        run_tpm_cmd(
            "tpm2_policypcr",
            &["-S", sess.to_str().unwrap(), "-l", pcrs, "-L", policy.to_str().unwrap(), "-Q"],
            tcti,
        )?;
        let _ = run_tpm_cmd("tpm2_flushcontext", &[sess.to_str().unwrap(), "-Q"], tcti);
        run_tpm_cmd(
            "tpm2_create",
            &[
                "-C",
                primary.to_str().unwrap(),
                "-i",
                raw_in.to_str().unwrap(),
                "-L",
                policy.to_str().unwrap(),
                "-u",
                pub_path.to_str().unwrap(),
                "-r",
                priv_path.to_str().unwrap(),
                "-Q",
            ],
            tcti,
        )
    } else {
        run_tpm_cmd(
            "tpm2_create",
            &[
                "-C",
                primary.to_str().unwrap(),
                "-i",
                raw_in.to_str().unwrap(),
                "-u",
                pub_path.to_str().unwrap(),
                "-r",
                priv_path.to_str().unwrap(),
                "-Q",
            ],
            tcti,
        )
    };
    let _ = run_tpm_cmd("tpm2_flushcontext", &["-t", "-Q"], tcti);
    let _ = std::fs::write(&raw_in, [0u8; 32]);
    let _ = std::fs::remove_file(&raw_in);
    res?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(pub_path, std::fs::Permissions::from_mode(0o600));
        let _ = std::fs::set_permissions(priv_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn run_tpm_cmd(bin: &str, args: &[&str], tcti: Option<&str>) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    if let Some(t) = tcti {
        cmd.env("TPM2TOOLS_TCTI", t);
    }
    let out = cmd.output().map_err(|e| format!("{bin}: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("{bin} failed ({}): {}", out.status, err.trim()));
    }
    Ok(out.stdout)
}

struct TempTpmDir {
    path: PathBuf,
}

impl TempTpmDir {
    fn new(prefix: &str) -> Result<Self, String> {
        let mut r = [0u8; 8];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut r);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{}", std::process::id(), hex::encode(r)));
        std::fs::create_dir_all(&path).map_err(|e| format!("create tmp dir: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700));
        }
        Ok(Self { path })
    }
}

impl Drop for TempTpmDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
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
