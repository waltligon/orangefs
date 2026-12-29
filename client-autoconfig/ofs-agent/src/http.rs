use anyhow::{anyhow, Result};

pub fn get(url: &str) -> Result<Vec<u8>> {
    let resp = reqwest::blocking::Client::builder()
        .danger_accept_invalid_certs(allow_insecure())
        .build()?
        .get(url)
        .send()?;
    if !resp.status().is_success() {
        return Err(anyhow!("GET {url} -> {}", resp.status()));
    }
    Ok(resp.bytes()?.to_vec())
}

pub fn post_form(url: &str, form: &[(&str, &str)]) -> Result<serde_json::Value> {
    let resp = reqwest::blocking::Client::builder()
        .danger_accept_invalid_certs(allow_insecure())
        .build()?
        .post(url)
        .form(form)
        .send()?;
    let status = resp.status();
    let body = resp.text()?;
    if !status.is_success() {
        return Err(anyhow!("POST {url} -> {status}: {body}"));
    }
    Ok(serde_json::from_str(&body)?)
}

pub fn post_json(
    url: &str,
    token: &str,
    dpop: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value> {
    let resp = reqwest::blocking::Client::builder()
        .danger_accept_invalid_certs(allow_insecure())
        .build()?
        .post(url)
        .header("Authorization", format!("DPoP {token}"))
        .header("DPoP", dpop)
        .json(body)
        .send()?;
    let status = resp.status();
    let text = resp.text()?;
    if !status.is_success() {
        return Err(anyhow!("POST {url} -> {status}: {text}"));
    }
    Ok(serde_json::from_str(&text)?)
}

fn allow_insecure() -> bool {
    std::env::var("ORANGEFS_INSECURE_HTTP").ok().as_deref() == Some("1")
}

pub struct ReqwestFetcher;

impl ofs_profile::oidf::Fetcher for ReqwestFetcher {
    fn get(&self, url: &str) -> ofs_profile::Result<Vec<u8>> {
        get(url).map_err(|e| ofs_profile::ProfileError::msg(e.to_string()))
    }
}
