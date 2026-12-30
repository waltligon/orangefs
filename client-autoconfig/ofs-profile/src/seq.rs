use crate::error::{ProfileError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PinRecord {
    pub entity_id: String,
    pub trust_anchor: String,
    pub profile_id: String,
    pub highest_seq: u64,
    pub key_thumbprints: Vec<String>,
    pub last_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SeqStore {
    pub pins: BTreeMap<String, PinRecord>,
}

impl SeqStore {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(path)?;
        Ok(serde_json::from_str(&text)?)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(tmp, path)?;
        Ok(())
    }

    pub fn check_and_update(
        &mut self,
        entity_id: &str,
        trust_anchor: &str,
        profile_id: &str,
        seq: u64,
        thumbprints: &[String],
        payload_hash: &str,
    ) -> Result<()> {
        if let Some(prev) = self.pins.get(profile_id) {
            if prev.entity_id != entity_id {
                return Err(ProfileError::msg(
                    "profile_id is pinned to a different entity ID",
                ));
            }
            if prev.trust_anchor != trust_anchor {
                return Err(ProfileError::msg(
                    "later fetches must chain to the same trust anchor",
                ));
            }
            if seq < prev.highest_seq {
                return Err(ProfileError::msg(format!(
                    "profile seq {seq} is lower than highest seen {}",
                    prev.highest_seq
                )));
            }
        }
        self.pins.insert(
            profile_id.to_string(),
            PinRecord {
                entity_id: entity_id.into(),
                trust_anchor: trust_anchor.into(),
                profile_id: profile_id.into(),
                highest_seq: seq,
                key_thumbprints: thumbprints.to_vec(),
                last_hash: Some(payload_hash.into()),
            },
        );
        Ok(())
    }
}

pub fn default_store_path(state_dir: &Path) -> PathBuf {
    state_dir.join("profile-seq.json")
}
