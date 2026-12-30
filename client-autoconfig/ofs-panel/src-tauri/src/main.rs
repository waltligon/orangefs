#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde_json::{json, Value};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

#[tauri::command]
fn pending_join_url() -> Option<String> {
    if let Ok(url) = std::env::var("ORANGEFS_JOIN_URL") {
        if !url.is_empty() {
            return Some(url);
        }
    }
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--join") {
        return args.get(i + 1).cloned();
    }
    std::fs::read_to_string(r"C:\ProgramData\OrangeFS\join.url")
        .ok()
        // The installer writes the URL quoted so that '&' in a query string
        // is not run by cmd.exe; strip the quotes. Only https URLs are offered.
        .map(|s| s.trim().trim_matches('"').trim().to_string())
        .filter(|s| s.starts_with("https://"))
}

/// Open the agent's pending sign-in URL in the user's default browser.
/// The agent runs as a service and cannot show a browser itself. The URL is
/// passed as a single argument to explorer.exe, never through cmd.exe, so
/// characters such as '&' in an identity provider URL are not run.
#[tauri::command]
fn open_auth_url(url: String) -> Result<(), String> {
    let parsed = url::Url::parse(&url).map_err(|e| e.to_string())?;
    if parsed.scheme() != "https" && parsed.scheme() != "http" {
        return Err("only http(s) sign-in URLs are opened".into());
    }
    #[cfg(windows)]
    let opener = "explorer.exe";
    #[cfg(target_os = "macos")]
    let opener = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let opener = "xdg-open";
    std::process::Command::new(opener)
        .arg(parsed.as_str())
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn agent_rpc(method: String, params: Option<Value>) -> Result<Value, String> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params.unwrap_or(json!({}))
    });
    let endpoint = std::env::var("ORANGEFS_AGENT_SOCKET").unwrap_or_else(|_| {
        if cfg!(windows) {
            r"\\.\pipe\orangefs-agent".to_string()
        } else {
            ofs_agent::join::state_dir()
                .join("agent.sock")
                .display()
                .to_string()
        }
    });
    let resp = ofs_agent::ipc::client_call(&endpoint, &req).map_err(|e| e.to_string())?;
    if let Some(err) = resp.get("error") {
        return Err(err
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("agent error")
            .to_string());
    }
    Ok(resp.get("result").cloned().unwrap_or(json!(null)))
}

fn main() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![agent_rpc, pending_join_url, open_auth_url])
        .setup(|app| {
            let show = MenuItem::with_id(app, "show", "Open OrangeFS", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &quit])?;
            let _tray = TrayIconBuilder::new()
                .menu(&menu)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .build(app)?;
            if app.get_webview_window("main").is_none() {
                WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                    .title("OrangeFS")
                    .inner_size(720.0, 560.0)
                    .visible(true)
                    .build()?;
            }
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.set_focus();
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running OrangeFS panel");
}
