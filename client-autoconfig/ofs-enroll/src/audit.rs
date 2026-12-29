use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

pub struct AuditLog {
    path: PathBuf,
    prev: String,
}

impl AuditLog {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut prev = "0".repeat(64);
        if path.exists() {
            let f = File::open(path)?;
            for line in BufReader::new(f).lines() {
                let line = line?;
                if line.trim().is_empty() {
                    continue;
                }
                let v: Value = serde_json::from_str(&line)?;
                if let Some(h) = v.get("hash").and_then(|x| x.as_str()) {
                    prev = h.to_string();
                }
            }
        }
        Ok(Self {
            path: path.to_path_buf(),
            prev,
        })
    }

    pub fn append(&mut self, event: Value) -> Result<String> {
        let mut body = event;
        if let Some(obj) = body.as_object_mut() {
            obj.insert("prev_hash".into(), json!(self.prev));
            obj.insert(
                "ts".into(),
                json!(std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs()),
            );
        }
        let canon = serde_json::to_vec(&body)?;
        let hash = hex::encode(Sha256::digest(&canon));
        if let Some(obj) = body.as_object_mut() {
            obj.insert("hash".into(), json!(hash));
        }
        let mut f = OpenOptions::new().create(true).append(true).open(&self.path)?;
        writeln!(f, "{}", serde_json::to_string(&body)?)?;
        self.prev = hash.clone();
        Ok(hash)
    }

    pub fn verify(path: &Path) -> Result<()> {
        let f = File::open(path)?;
        let mut prev = "0".repeat(64);
        for line in BufReader::new(f).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let mut v: Value = serde_json::from_str(&line)?;
            let hash = v
                .get("hash")
                .and_then(|x| x.as_str())
                .ok_or_else(|| anyhow!("audit line missing hash"))?
                .to_string();
            let got_prev = v.get("prev_hash").and_then(|x| x.as_str()).unwrap_or("");
            if got_prev != prev {
                return Err(anyhow!("audit hash chain broken"));
            }
            v.as_object_mut().unwrap().remove("hash");
            let canon = serde_json::to_vec(&v)?;
            let expect = hex::encode(Sha256::digest(&canon));
            if expect != hash {
                return Err(anyhow!("audit hash mismatch"));
            }
            prev = hash;
        }
        Ok(())
    }
}
