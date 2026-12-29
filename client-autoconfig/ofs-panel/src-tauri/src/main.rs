#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde_json::{json, Value};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

#[tauri::command]
fn agent_rpc(method: String, params: Option<Value>) -> Result<Value, String> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params.unwrap_or(json!({}))
    });
    let endpoint = std::env::var("ORANGEFS_AGENT_SOCKET").unwrap_or_else(|_| {
        ofs_agent::join::state_dir()
            .join("agent.sock")
            .display()
            .to_string()
    });
    let resp = match ofs_agent::ipc::client_call(&endpoint, &req) {
        Ok(v) => v,
        Err(_) => ofs_agent::rpc::handle(&req),
    };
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
        .invoke_handler(tauri::generate_handler![agent_rpc])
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
                    .visible(false)
                    .build()?;
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running OrangeFS panel");
}
