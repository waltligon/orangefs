//! Revocation state and the reconcile step (target update + SIGHUP).

use crate::config::Config;
use crate::fsconf::{self, UpdateOutcome};
use crate::kidfile;
use crate::mapping::MapLoader;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn log(msg: &str) {
    let t = now_secs();
    let mut out = std::io::stderr();
    let _ = writeln!(out, "[{t}] ofs-revocation-sidecar: {msg}");
}

pub struct Engine {
    pub cfg: Config,
    pub map: MapLoader,
    /// Static RevokedKeyIDs captured at startup (when preserve_existing_revoked).
    pub baseline: BTreeSet<String>,
    /// Latest verified full subject set per feed URL.
    pub feed_subjects: BTreeMap<String, BTreeSet<String>>,
    /// Subjects revoked by verified SSF/CAEP push events.
    pub ssf_subjects: BTreeSet<String>,
    /// Seen SET jti values (replay log; revocation is idempotent anyway).
    pub seen_jti: BTreeSet<String>,
    /// Set when the config was written but SIGHUP could not be delivered.
    pub pending_signal: bool,
    pub signals_sent: u64,
    pub writes: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reconcile {
    Unchanged,
    Updated { kids: usize, signaled: bool },
}

impl Engine {
    pub fn new(cfg: Config) -> Result<Engine, String> {
        let map = MapLoader::new(&cfg.subject_kid_map)?;
        let existing = Self::read_target(&cfg)?;
        let baseline = if cfg.preserve_existing_revoked { existing } else { BTreeSet::new() };
        let mut ssf_subjects = BTreeSet::new();
        if let Some(sf) = &cfg.state_file {
            if sf.exists() {
                let t = fs::read_to_string(sf).map_err(|e| format!("cannot read state file: {e}"))?;
                let v: Vec<String> = serde_json::from_str(&t)
                    .map_err(|e| format!("invalid state file {}: {e}", sf.display()))?;
                ssf_subjects.extend(v);
            }
        }
        Ok(Engine {
            cfg,
            map,
            baseline,
            feed_subjects: BTreeMap::new(),
            ssf_subjects,
            seen_jti: BTreeSet::new(),
            pending_signal: false,
            signals_sent: 0,
            writes: 0,
        })
    }

    /// The file the sidecar writes: the dedicated kid list or legacy fs.conf.
    pub fn target_path(&self) -> &std::path::Path {
        if let Some(f) = &self.cfg.revoked_key_ids_file {
            f
        } else {
            self.cfg.orangefs_config.as_deref().expect("validated: one target")
        }
    }

    /// Kids currently recorded in the configured target. A missing dedicated
    /// kid list is empty; a missing fs.conf is an error.
    fn read_target(cfg: &Config) -> Result<BTreeSet<String>, String> {
        if let Some(f) = &cfg.revoked_key_ids_file {
            return kidfile::read_file(f).map_err(|e| e.to_string());
        }
        let c = cfg.orangefs_config.as_ref().ok_or("no revocation target configured")?;
        let text = fs::read_to_string(c).map_err(|e| format!("cannot read {}: {e}", c.display()))?;
        fsconf::read_revoked(&text).map_err(|e| e.to_string())
    }

    pub fn save_state(&self) -> Result<(), String> {
        if let Some(sf) = &self.cfg.state_file {
            let v: Vec<&String> = self.ssf_subjects.iter().collect();
            let data = serde_json::to_string(&v).unwrap();
            let tmp = sf.with_extension("tmp");
            fs::write(&tmp, data).map_err(|e| format!("cannot write state: {e}"))?;
            fs::rename(&tmp, sf).map_err(|e| format!("cannot replace state: {e}"))?;
        }
        Ok(())
    }

    /// Record subjects revoked by a verified SET. Returns true if new.
    pub fn add_ssf_subjects(&mut self, subs: &[String]) -> bool {
        let mut changed = false;
        for s in subs {
            if self.ssf_subjects.insert(s.clone()) {
                changed = true;
            }
        }
        changed
    }

    /// Compute the effective RevokedKeyIDs set.
    pub fn effective_kids(&self) -> BTreeSet<String> {
        let mut kids = self.baseline.clone();
        let mut subjects: BTreeSet<&String> = BTreeSet::new();
        for set in self.feed_subjects.values() {
            subjects.extend(set.iter());
        }
        subjects.extend(self.ssf_subjects.iter());
        for s in subjects {
            match self.map.current.kids_for(s) {
                Some(k) => kids.extend(k.iter().cloned()),
                None => log(&format!("revoked subject '{s}' has no kid mapping; ignored")),
            }
        }
        kids
    }

    /// Apply the effective set: rewrite the target (dedicated kid list or fs.conf)
    /// atomically only if it changed,
    /// then SIGHUP pvfs2-server.
    pub fn reconcile(&mut self) -> Result<Reconcile, String> {
        match self.map.reload_if_changed() {
            Ok(true) => log(&format!("subject map reloaded ({} subjects)", self.map.current.len())),
            Ok(false) => {}
            Err(e) => log(&format!("subject map reload failed, keeping previous map: {e}")),
        }
        let mut kids = self.effective_kids();
        if self.cfg.preserve_existing_revoked {
            // Also keep entries an administrator added to the target while the sidecar runs.
            kids.extend(Self::read_target(&self.cfg)?);
        }
        let outcome = if let Some(f) = &self.cfg.revoked_key_ids_file {
            kidfile::update_file(f, &kids)
        } else {
            let c = self.cfg.orangefs_config.as_ref().expect("validated: one target");
            fsconf::update_file(c, &kids)
        };
        match outcome.map_err(|e| e.to_string())? {
            UpdateOutcome::Unchanged => {
                if self.pending_signal {
                    let ok = self.signal()?;
                    self.pending_signal = !ok;
                }
                Ok(Reconcile::Unchanged)
            }
            UpdateOutcome::Written => {
                self.writes += 1;
                log(&format!(
                    "{} updated in {} ({} kids: {})",
                    if self.cfg.revoked_key_ids_file.is_some() { "revoked kid list" } else { "RevokedKeyIDs" },
                    self.target_path().display(),
                    kids.len(),
                    kids.iter().cloned().collect::<Vec<_>>().join(",")
                ));
                let ok = self.signal()?;
                self.pending_signal = !ok;
                Ok(Reconcile::Updated { kids: kids.len(), signaled: ok })
            }
        }
    }

    fn signal(&mut self) -> Result<bool, String> {
        let raw = match fs::read_to_string(&self.cfg.server_pid_file) {
            Ok(s) => s,
            Err(e) => {
                log(&format!("cannot read pid file {}: {e}; SIGHUP deferred", self.cfg.server_pid_file.display()));
                return Ok(false);
            }
        };
        let pid: i32 = match raw.trim().parse() {
            Ok(p) if p > 1 => p,
            _ => {
                log("pid file does not contain a valid pid; SIGHUP deferred");
                return Ok(false);
            }
        };
        if !self.cfg.allow_any_pid_process {
            let cmd = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let cmd = String::from_utf8_lossy(&cmd).replace('\0', " ");
            if !cmd.contains("pvfs2-server") {
                log(&format!("pid {pid} is not a pvfs2-server process ('{}'); not signaling", cmd.trim()));
                return Ok(false);
            }
        }
        let rc = unsafe { libc::kill(pid, libc::SIGHUP) };
        if rc != 0 {
            log(&format!("kill({pid}, SIGHUP) failed: {}", std::io::Error::last_os_error()));
            return Ok(false);
        }
        self.signals_sent += 1;
        log(&format!("sent SIGHUP to pvfs2-server pid {pid}"));
        Ok(true)
    }
}
