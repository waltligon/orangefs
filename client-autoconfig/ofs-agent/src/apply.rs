//! Apply managed configuration to the running OrangeFS client across
//! Windows, macOS, and Linux, supporting per-mount hot add and remove without
//! restarting the shared client service when only mount entries change.

use crate::config_out::{ManagedDiff, MountEntry};
use std::path::Path;

fn restarts_disabled() -> bool {
    std::env::var("ORANGEFS_AGENT_NO_RESTART").ok().as_deref() == Some("1")
}

/// Apply a computed managed-configuration delta.
///
/// - No changes: signal credential reload only (all mounts stay up).
/// - Global settings changed: restart the shared client service.
/// - Mount-only delta: hot add/remove individual mounts without dropping
///   unaffected mounts.
pub fn apply_diff(state_dir: &Path, diff: &ManagedDiff) {
    if restarts_disabled() {
        return;
    }

    // Optional external mount helper hook (used for site-specific Linux/Mac
    // mount wrappers and automated testing).
    if let Ok(helper) = std::env::var("ORANGEFS_MOUNT_HELPER") {
        if !helper.is_empty() {
            apply_with_helper(&helper, state_dir, diff);
            return;
        }
    }

    if diff.is_empty() {
        reload_credentials();
        return;
    }
    if diff.global_changed {
        restart_client();
        return;
    }

    // Per-mount hot add/remove path (global settings unchanged).
    apply_mount_delta(state_dir, diff);
}

fn apply_with_helper(helper: &str, state_dir: &Path, diff: &ManagedDiff) {
    let run = |args: &[&str]| {
        let _ = std::process::Command::new(helper)
            .args(args)
            .env("ORANGEFS_AGENT_STATE", state_dir)
            .status();
    };
    if diff.is_empty() {
        run(&["reload-creds"]);
        return;
    }
    if diff.global_changed {
        run(&["restart"]);
        return;
    }
    for m in &diff.removed {
        run(&["remove", &m.id, &m.name, &m.uri, &m.point]);
    }
    for (old, new) in &diff.modified {
        run(&["remove", &old.id, &old.name, &old.uri, &old.point]);
        run(&["add", &new.id, &new.name, &new.uri, &new.point]);
    }
    for m in &diff.added {
        run(&["add", &m.id, &m.name, &m.uri, &m.point]);
    }
}

fn apply_mount_delta(_state_dir: &Path, diff: &ManagedDiff) {
    #[cfg(windows)]
    {
        let _ = diff;
        if !signal_reload_mounts_windows() {
            // Older Windows client binary without Global\OrangeFSClientReloadMounts:
            // fall back safely to a service restart.
            restart_client();
        }
    }

    #[cfg(target_os = "macos")]
    {
        let helper = std::env::var("OFS_MAC_MOUNT_SCRIPT")
            .unwrap_or_else(|_| "/usr/local/orangefs/bin/ofs-mount.sh".to_string());
        for m in &diff.removed {
            let _ = std::process::Command::new(&helper)
                .args(["unmount", &m.name])
                .status();
        }
        for (old, new) in &diff.modified {
            let _ = std::process::Command::new(&helper)
                .args(["unmount", &old.name])
                .status();
            let _ = std::process::Command::new(&helper)
                .args(["mount", &new.name])
                .status();
        }
        for m in &diff.added {
            let _ = std::process::Command::new(&helper)
                .args(["mount", &m.name])
                .status();
        }
    }

    #[cfg(target_os = "linux")]
    {
        let unmount_one = |m: &MountEntry| {
            let _ = std::process::Command::new("umount").arg(&m.point).status();
        };
        let mount_one = |m: &MountEntry| {
            let _ = std::fs::create_dir_all(&m.point);
            let mut cmd = std::process::Command::new("mount");
            cmd.args(["-t", "pvfs2"]);
            if m.read_only {
                cmd.args(["-o", "ro"]);
            }
            cmd.args([&m.uri, &m.point]);
            let _ = cmd.status();
        };
        for m in &diff.removed {
            unmount_one(m);
        }
        for (old, new) in &diff.modified {
            unmount_one(old);
            mount_one(new);
        }
        for m in &diff.added {
            mount_one(m);
        }
    }
}

#[cfg(windows)]
fn signal_reload_mounts_windows() -> bool {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};
    let name: Vec<u16> = OsStr::new("Global\\OrangeFSClientReloadMounts")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let event = OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr());
        if !event.is_null() {
            SetEvent(event);
            CloseHandle(event);
            return true;
        }
    }
    false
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
    #[cfg(target_os = "macos")]
    {
        let helper = std::env::var("OFS_MAC_MOUNT_SCRIPT")
            .unwrap_or_else(|_| "/usr/local/orangefs/bin/ofs-mount.sh".to_string());
        let _ = std::process::Command::new(&helper).arg("unmount").status();
        let uid = unsafe { libc::getuid() };
        let _ = std::process::Command::new("launchctl")
            .args(["kickstart", "-k", &format!("gui/{uid}/com.omnibond.orangefs-agent")])
            .status();
        let _ = std::process::Command::new(&helper).arg("mount").status();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("systemctl")
            .args(["try-reload-or-restart", "orangefs-client"])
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
