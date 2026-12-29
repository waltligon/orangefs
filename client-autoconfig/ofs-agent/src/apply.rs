//! Apply managed configuration to the running Windows client.
//! Join, mount changes and leave restart the client service, which is
//! the safe way to add or drop mounts. Renewal only asks the client to
//! drop cached credentials so open mounts stay up.

pub fn restart_client() {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("sc.exe")
            .args(["stop", "OrangeFS Client"])
            .status();
        std::thread::sleep(std::time::Duration::from_secs(2));
        let _ = std::process::Command::new("sc.exe")
            .args(["start", "OrangeFS Client"])
            .status();
    }
}

pub fn reload_credentials() {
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
