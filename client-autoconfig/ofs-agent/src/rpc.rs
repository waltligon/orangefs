use crate::join::{join, leave, load_state, preview_join, renew, save_state, state_dir};
use anyhow::Result;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};

pub fn handle(req: &Value) -> Value {
    let id = req.get("id").cloned().unwrap_or(json!(null));
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(json!({}));
    match dispatch(method, &params) {
        Ok(result) => json!({"jsonrpc":"2.0","id": id, "result": result}),
        Err(e) => json!({"jsonrpc":"2.0","id": id, "error": {"code": -32000, "message": e.to_string()}}),
    }
}

fn dispatch(method: &str, params: &Value) -> Result<Value> {
    let dir = state_dir();
    match method {
        "profiles.list" => {
            let st = load_state(&dir);
            if st.profile_id.is_some() {
                Ok(json!([{
                    "profile_id": st.profile_id,
                    "seq": st.seq,
                    "exp": st.cert_exp,
                    "org": st.organization,
                    "state": if st.revoked { "revoked" } else { "joined" }
                }]))
            } else {
                Ok(json!([]))
            }
        }
        "join.begin" => {
            let url = params.get("url").and_then(|v| v.as_str()).unwrap_or("");
            preview_join(url)
        }
        "join.confirm" => {
            let url = params
                .get("url")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| std::env::var("ORANGEFS_PROFILE_URL").ok())
                .unwrap_or_default();
            let mounts = params
                .get("mounts")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let headless = params.get("headless").and_then(|v| v.as_bool()).unwrap_or(false);
            let st = join(&url, &mounts, headless)?;
            Ok(serde_json::to_value(st)?)
        }
        "mounts.set" => {
            let mut st = load_state(&dir);
            if let Some(id) = params.get("id").and_then(|v| v.as_str()) {
                let enabled = params.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                if enabled && !st.mounts.iter().any(|m| m == id) {
                    st.mounts.push(id.to_string());
                }
                if !enabled {
                    st.mounts.retain(|m| m != id);
                }
                save_state(&dir, &st)?;
            }
            Ok(json!({"mounts": st.mounts}))
        }
        "status.get" => {
            let st = load_state(&dir);
            Ok(json!({
                "cert_exp": st.cert_exp,
                "next_renew": st.next_renew,
                "revoked": st.revoked,
                "vpn": "n/a",
                "username": st.username,
                "uid": st.uid,
                "seq": st.seq,
                "org": st.organization,
                "kid": st.kid
            }))
        }
        "events.subscribe" => Ok(json!({"subscribed": true})),
        "diag.export" => {
            let st = load_state(&dir);
            Ok(json!({
                "org": st.organization,
                "seq": st.seq,
                "username": st.username,
                "uid": st.uid,
                "cert_exp": st.cert_exp,
                "revoked": st.revoked,
                "note": "keys, tokens and CSRs are omitted"
            }))
        }
        "leave" => {
            leave()?;
            Ok(json!({"left": true}))
        }
        "renew" => Ok(serde_json::to_value(renew()?)?),
        other => anyhow::bail!("unknown method {other}"),
    }
}

pub fn serve_stdio() -> Result<()> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let req: Value = serde_json::from_str(&line)?;
        let resp = handle(&req);
        writeln!(stdout, "{}", serde_json::to_string(&resp)?)?;
        stdout.flush()?;
    }
    Ok(())
}

#[cfg(unix)]
pub fn serve_unix(path: &std::path::Path) -> Result<()> {
    use std::os::unix::net::UnixListener;
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let listener = UnixListener::bind(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
    }
    for stream in listener.incoming() {
        let stream = stream?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut writer = stream;
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            continue;
        }
        let req: Value = serde_json::from_str(&line)?;
        let resp = handle(&req);
        writeln!(writer, "{}", serde_json::to_string(&resp)?)?;
    }
    Ok(())
}

#[cfg(windows)]
pub fn serve_pipe() -> Result<()> {
    // Named pipe \\.\pipe\orangefs-agent. A full Win32 implementation is
    // registered by the installer; this process also accepts stdio JSON-RPC.
    serve_stdio()
}
