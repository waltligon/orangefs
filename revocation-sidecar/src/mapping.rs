//! Federated subject -> OrangeFS kid mapping (JSON or TOML), reloaded on change.

use crate::fsconf::normalize_kid;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Debug, Default, Clone)]
pub struct SubjectMap {
    map: BTreeMap<String, BTreeSet<String>>,
}

fn insert(map: &mut BTreeMap<String, BTreeSet<String>>, sub: &str, kids: &toml::Value) -> Result<(), String> {
    let mut set = BTreeSet::new();
    let items: Vec<&toml::Value> = match kids {
        toml::Value::Array(a) => a.iter().collect(),
        toml::Value::String(_) => vec![kids],
        _ => return Err(format!("subject '{sub}': kids must be a string or array of strings")),
    };
    for it in items {
        let s = it.as_str().ok_or_else(|| format!("subject '{sub}': kid is not a string"))?;
        set.insert(normalize_kid(s).ok_or_else(|| format!("subject '{sub}': invalid kid '{s}'"))?);
    }
    map.entry(sub.to_string()).or_default().extend(set);
    Ok(())
}

impl SubjectMap {
    pub fn parse(text: &str, hint_json: bool) -> Result<SubjectMap, String> {
        let mut map = BTreeMap::new();
        let t = text.trim_start();
        if hint_json || t.starts_with('{') {
            let v: serde_json::Value =
                serde_json::from_str(text).map_err(|e| format!("invalid JSON subject map: {e}"))?;
            let obj = v.as_object().ok_or("subject map must be a JSON object")?;
            let table = if let Some(s) = obj.get("subjects").and_then(|s| s.as_object()) {
                s
            } else {
                obj
            };
            for (sub, kids) in table {
                let tv: toml::Value = serde_json::from_str(&kids.to_string())
                    .map_err(|e| format!("subject '{sub}': {e}"))?;
                insert(&mut map, sub, &tv)?;
            }
        } else {
            let v: toml::Value = toml::from_str(text).map_err(|e| format!("invalid TOML subject map: {e}"))?;
            let table = v
                .get("subjects")
                .and_then(|s| s.as_table())
                .or_else(|| v.as_table())
                .ok_or("subject map must be a TOML table")?;
            for (sub, kids) in table {
                insert(&mut map, sub, kids)?;
            }
        }
        Ok(SubjectMap { map })
    }

    pub fn kids_for(&self, sub: &str) -> Option<&BTreeSet<String>> {
        self.map.get(sub)
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Cached map that reloads when the file's mtime or size changes.
pub struct MapLoader {
    path: PathBuf,
    stamp: Option<(SystemTime, u64)>,
    pub current: SubjectMap,
}

impl MapLoader {
    pub fn new(path: &Path) -> Result<MapLoader, String> {
        let mut l = MapLoader { path: path.to_path_buf(), stamp: None, current: SubjectMap::default() };
        l.reload_if_changed()?;
        Ok(l)
    }

    /// Reload if changed. On a parse error the previous map is kept and the error returned.
    pub fn reload_if_changed(&mut self) -> Result<bool, String> {
        let md = std::fs::metadata(&self.path)
            .map_err(|e| format!("cannot stat subject map {}: {e}", self.path.display()))?;
        let stamp = (md.modified().unwrap_or(SystemTime::UNIX_EPOCH), md.len());
        if self.stamp == Some(stamp) {
            return Ok(false);
        }
        let text = std::fs::read_to_string(&self.path)
            .map_err(|e| format!("cannot read subject map {}: {e}", self.path.display()))?;
        let json = self.path.extension().map(|e| e == "json").unwrap_or(false);
        let m = SubjectMap::parse(&text, json)?;
        self.current = m;
        self.stamp = Some(stamp);
        Ok(true)
    }
}
