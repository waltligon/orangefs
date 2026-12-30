//! Apply managed configuration to the running Windows client.
//! Join, mount changes and leave restart the client service, which is
//! the safe way to add or drop mounts. Renewal only asks the client to
//! drop cached credentials so open mounts stay up.

fn restarts_disabled() -> bool {
    std::env::var("ORANGEFS_AGENT_NO_RESTART").ok().as_deref() == Some("1")
}

pub fn restart_client() {
    if restarts_disabled() {
        return;
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("sc.exe")
            .args(["stop", "OrangeFS Client"])
            .status();
        // Unmounting can take longer than a fixed delay. Starting while the
        // service is still STOP_PENDING fails and leaves every mount down.
        for _ in 0..60 {
            let stopped = std::process::Command::new("sc.exe")
                .args(["query", "OrangeFS Client"])
                .output()
                .map(|o| {
                    let text = String::from_utf8_lossy(&o.stdout).to_string();
                    text.contains("STOPPED") || text.contains(": 1 ")
                })
                .unwrap_or(true);
            if stopped {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        let _ = std::process::Command::new("sc.exe")
            .args(["start", "OrangeFS Client"])
            .status();
    }
}

pub fn reload_credentials() {
    if restarts_disabled() {
        return;
    }
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};
        let name: Vec<u16> = OsStr::new("Global\\OrangeFSClientReloadCreds")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let event = OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr());
            if !event.is_null() {
                SetEvent(event);
                CloseHandle(event);
            }
        }
    }
}
