//! Atomic rewriting of the `RevokedKeyIDs` line inside `<Security>` of an
//! OrangeFS server `fs.conf`. Every other byte of the file is preserved.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

#[derive(Debug)]
pub struct ConfError(pub String);
impl std::fmt::Display for ConfError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for ConfError {}

/// True for a valid OrangeFS key id: exactly 32 hex characters.
pub fn valid_kid(k: &str) -> bool {
    k.len() == 32 && k.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn normalize_kid(k: &str) -> Option<String> {
    let k = k.trim();
    if valid_kid(k) {
        Some(k.to_ascii_lowercase())
    } else {
        None
    }
}

fn is_tag(line: &str, tag: &str) -> bool {
    line.trim().eq_ignore_ascii_case(tag)
}

fn key_of(line: &str) -> Option<&str> {
    let t = line.trim_start();
    if t.starts_with('#') {
        return None;
    }
    t.split_whitespace().next()
}

/// Locate the <Security> ... </Security> block as line index ranges.
fn security_bounds(lines: &[&str]) -> Result<(usize, usize), ConfError> {
    let mut start = None;
    for (i, l) in lines.iter().enumerate() {
        if is_tag(l, "<Security>") {
            if start.is_some() {
                return Err(ConfError("more than one <Security> section".into()));
            }
            start = Some(i);
        } else if is_tag(l, "</Security>") {
            if let Some(s) = start {
                return Ok((s, i));
            }
        }
    }
    Err(ConfError("no <Security> section in the OrangeFS config".into()))
}

fn split_lines(text: &str) -> Vec<&str> {
    // Keep line terminators so untouched lines are byte-identical.
    text.split_inclusive('\n').collect()
}

fn strip_eol(line: &str) -> (&str, &str) {
    if let Some(b) = line.strip_suffix("\r\n") {
        (b, "\r\n")
    } else if let Some(b) = line.strip_suffix('\n') {
        (b, "\n")
    } else {
        (line, "")
    }
}

/// Read the current RevokedKeyIDs inside <Security>. Invalid entries are reported.
pub fn read_revoked(text: &str) -> Result<BTreeSet<String>, ConfError> {
    let lines = split_lines(text);
    let (s, e) = security_bounds(&lines)?;
    let mut out = BTreeSet::new();
    for l in &lines[s + 1..e] {
        let (body, _) = strip_eol(l);
        if key_of(body).map(|k| k.eq_ignore_ascii_case("RevokedKeyIDs")) == Some(true) {
            let rest = body.trim_start().split_once(char::is_whitespace).map(|x| x.1).unwrap_or("");
            for tok in rest.split(|c: char| c == ',' || c.is_whitespace()) {
                if tok.is_empty() {
                    continue;
                }
                match normalize_kid(tok) {
                    Some(k) => {
                        out.insert(k);
                    }
                    None => {
                        return Err(ConfError(format!("existing RevokedKeyIDs entry '{tok}' is not a 32-hex-char kid")))
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Return the config text with RevokedKeyIDs set to `kids` (sorted).
pub fn rewrite(text: &str, kids: &BTreeSet<String>) -> Result<String, ConfError> {
    for k in kids {
        if !valid_kid(k) || *k != k.to_ascii_lowercase() {
            return Err(ConfError(format!("refusing to write invalid kid '{k}'")));
        }
    }
    let lines = split_lines(text);
    let (s, e) = security_bounds(&lines)?;
    let value = kids.iter().cloned().collect::<Vec<_>>().join(",");
    let mut out = String::with_capacity(text.len() + 64);
    let mut replaced = false;
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        if i > s && i < e {
            let (body, eol) = strip_eol(l);
            if key_of(body).map(|k| k.eq_ignore_ascii_case("RevokedKeyIDs")) == Some(true) {
                if replaced {
                    // Drop duplicate RevokedKeyIDs lines inside <Security>.
                    i += 1;
                    continue;
                }
                replaced = true;
                if kids.is_empty() {
                    // Remove the line entirely when nothing is revoked.
                    i += 1;
                    continue;
                }
                let indent: String = body.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
                let eol = if eol.is_empty() { "\n" } else { eol };
                out.push_str(&format!("{indent}RevokedKeyIDs {value}{eol}"));
                i += 1;
                continue;
            }
        }
        if i == e && !replaced && !kids.is_empty() {
            // Insert before </Security>, copying the indentation of the previous option line.
            let indent = lines[s + 1..e]
                .iter()
                .rev()
                .map(|p| strip_eol(p).0)
                .find(|p| !p.trim().is_empty())
                .map(|p| p.chars().take_while(|c| *c == ' ' || *c == '\t').collect::<String>())
                .unwrap_or_else(|| "    ".into());
            let eol = if l.contains("\r\n") || text.contains("\r\n") { "\r\n" } else { "\n" };
            // If </Security> is on a line without a preceding newline at EOF of previous line, fine.
            if !out.is_empty() && !out.ends_with('\n') {
                out.push_str(eol);
            }
            out.push_str(&format!("{indent}RevokedKeyIDs {value}{eol}"));
            replaced = true;
        }
        out.push_str(l);
        i += 1;
    }
    Ok(out)
}

#[derive(Debug, PartialEq, Eq)]
pub enum UpdateOutcome {
    Unchanged,
    Written,
}

/// Atomically set RevokedKeyIDs in `path`: write a temp file in the same
/// directory, fsync it, rename over the config, fsync the directory.
/// Returns Unchanged (and touches nothing) when the effective set already matches.
pub fn update_file(path: &Path, kids: &BTreeSet<String>) -> Result<UpdateOutcome, ConfError> {
    let text = fs::read_to_string(path)
        .map_err(|e| ConfError(format!("cannot read {}: {e}", path.display())))?;
    let current = read_revoked(&text)?;
    if current == *kids {
        return Ok(UpdateOutcome::Unchanged);
    }
    let new_text = rewrite(&text, kids)?;
    if new_text == text {
        return Ok(UpdateOutcome::Unchanged);
    }
    // Follow a symlinked config to its real target so the rename replaces the file.
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    let fname = target
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_else(|| "fs.conf".into());
    let tmp = dir.join(format!(".{fname}.ofs-revocation.{}.tmp", std::process::id()));
    let mode = fs::metadata(&target).map(|m| m.permissions().mode()).unwrap_or(0o644);
    let res = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).open(&tmp)?;
        f.set_permissions(fs::Permissions::from_mode(mode & 0o7777))?;
        f.write_all(new_text.as_bytes())?;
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
