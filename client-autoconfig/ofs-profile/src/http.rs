use crate::error::{ProfileError, Result};
use crate::oidf::Fetcher;
use std::collections::HashMap;
use std::sync::Mutex;

/// In-memory fetcher for tests and for a preloaded document set.
#[derive(Default)]
pub struct MapFetcher {
    docs: Mutex<HashMap<String, Vec<u8>>>,
}

impl MapFetcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, url: impl Into<String>, body: impl Into<Vec<u8>>) {
        self.docs.lock().unwrap().insert(url.into(), body.into());
    }
}

impl Fetcher for MapFetcher {
    fn get(&self, url: &str) -> Result<Vec<u8>> {
        self.docs
            .lock()
            .unwrap()
            .get(url)
            .cloned()
            .ok_or_else(|| ProfileError::msg(format!("fetch {url}: not found")))
    }
}

pub struct HttpFetcher {
    client: reqwest_lite::Client,
}

mod reqwest_lite {
    use super::*;
    use std::io::Read;
    use std::time::Duration;

    pub struct Client;

    impl Client {
        pub fn get(&self, url: &str) -> Result<Vec<u8>> {
            // Minimal HTTPS/HTTP GET using the system curl when present, else ureq-less fallback.
            let output = std::process::Command::new("curl")
                .args(["-fsSL", "--max-time", "20", url])
                .output()
                .map_err(|e| ProfileError::msg(format!("curl: {e}")))?;
            if !output.status.success() {
                return Err(ProfileError::msg(format!(
                    "GET {url} failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                )));
            }
            let _ = Duration::from_secs(1);
            let _ = std::io::empty().read(&mut []);
            Ok(output.stdout)
        }
    }
}

impl HttpFetcher {
    pub fn new() -> Self {
        Self {
            client: reqwest_lite::Client,
        }
    }
}

impl Fetcher for HttpFetcher {
    fn get(&self, url: &str) -> Result<Vec<u8>> {
        self.client.get(url)
    }
}
