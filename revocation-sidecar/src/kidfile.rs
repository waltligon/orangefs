//! Dedicated revoked-kid list file (`revoked_key_ids_file`), kept outside
//! `fs.conf` so that revocations never change the size of the server config
//! (which OrangeFS clients check for consistency across servers).
//!
//! Format: an optional `# managed by ofs-revocation-sidecar` header, then one
//! lowercase 32-hex kid per line. Readers also accept comma- or
//! whitespace-separated kids, blank lines and `#` comments.

use crate::fsconf::{normalize_kid, ConfError, UpdateOutcome};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

pub const HEADER: &str = "# managed by ofs-revocation-sidecar";

/// Parse a revoked-kid list. Missing files are treated as empty by callers.
pub fn parse(text: &str) -> Result<BTreeSet<String>, ConfError> {
    let mut out = BTreeSet::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Allow a trailing comment after the kids on a line.
        let body = line.split('#').next().unwrap_or("");
        for tok in body.split(|c: char| c == ',' || c.is_whitespace()) {
            if tok.is_empty() {
                continue;
            }
            match normalize_kid(tok) {
                Some(k) => {
                    out.insert(k);
                }
                None => {
                    return Err(ConfError(format!(
                        "revoked kid list entry '{tok}' is not a 32-hex-char kid"
                    )))
                }
            }
        }
    }
    Ok(out)
}

/// Read the list at `path`. A missing file is an empty list.
pub fn read_file(path: &Path) -> Result<BTreeSet<String>, ConfError> {
    match fs::read_to_string(path) {
        Ok(t) => parse(&t).map_err(|e| ConfError(format!("{}: {}", path.display(), e.0))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) => Err(ConfError(format!("cannot read {}: {e}", path.display()))),
    }
}

/// Canonical output: header comment, then sorted kids, one per line.
pub fn render(kids: &BTreeSet<String>) -> Result<String, ConfError> {
    let mut s = String::from(HEADER);
    s.push('\n');
    for k in kids {
        if !crate::fsconf::valid_kid(k) || *k != k.to_ascii_lowercase() {
            return Err(ConfError(format!("refusing to write invalid kid '{k}'")));
        }
        s.push_str(k);
        s.push('\n');
    }
    Ok(s)
}

/// Atomically replace the list at `path` when the set of kids differs.
/// Writes a temp file in the same directory, fsyncs it, renames it over the
/// target and fsyncs the directory. Returns Unchanged (touching nothing) when
/// the file already holds exactly this set.
pub fn update_file(path: &Path, kids: &BTreeSet<String>) -> Result<UpdateOutcome, ConfError> {
    let current = read_file(path)?;
    if current == *kids {
        return Ok(UpdateOutcome::Unchanged);
    }
    let text = render(kids)?;
    // Follow a symlink to its real target so the rename replaces the file.
    let target = if path.exists() {
        fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    let dir = target.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let fname = target
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_else(|| "revoked-key-ids".into());
    let tmp = dir.join(format!(".{fname}.ofs-revocation.{}.tmp", std::process::id()));
    let mode = fs::metadata(&target).map(|m| m.permissions().mode() & 0o7777).unwrap_or(0o644);
    let res = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).open(&tmp)?;
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, &target)?;
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(ConfError(format!("atomic update of {} failed: {e}", path.display())));
    }
    Ok(UpdateOutcome::Written)
}
