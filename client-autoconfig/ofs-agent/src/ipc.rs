//! Local JSON-RPC transport with caller authorization.
//! Unix: socket mode 0660, peer uid must be root or the socket owner.
//! Windows: named pipe `\\.\pipe\orangefs-agent`. SYSTEM and Administrators
//! have full access; Interactive users may read and write but not create
//! pipe instances. The agent creates the first instance and keeps it, so no
//! other process can own the name; remote clients are rejected.

use crate::rpc::handle;
use anyhow::{anyhow, Result};
use serde_json::Value;
#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};

#[cfg(unix)]
pub fn serve_unix(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::net::UnixListener;
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
    let owner = std::fs::metadata(path)?.uid();
    for stream in listener.incoming() {
        let stream = stream?;
        if let Err(e) = authorize_unix(&stream, owner) {
            let mut writer = stream;
            let _ = writeln!(
                writer,
                "{}",
                serde_json::json!({"jsonrpc":"2.0","error":{"code":-32001,"message": e.to_string()}})
            );
            continue;
        }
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

#[cfg(unix)]
fn authorize_unix(stream: &std::os::unix::net::UnixStream, owner: u32) -> Result<()> {
    let cred = peer_cred(stream)?;
    if cred == 0 || cred == owner {
        Ok(())
    } else {
        Err(anyhow!(
            "local control socket refused uid {cred}; only the agent owner or root may call"
        ))
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_cred(stream: &std::os::unix::net::UnixStream) -> Result<u32> {
    use std::os::fd::AsRawFd;
    #[repr(C)]
    struct Ucred {
        pid: i32,
        uid: u32,
        gid: u32,
    }
    let mut cred = Ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<Ucred>() as u32;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut _,
            &mut len,
        )
    };
    if rc != 0 {
        return Err(anyhow!("SO_PEERCRED failed"));
    }
    Ok(cred.uid)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn peer_cred(stream: &std::os::unix::net::UnixStream) -> Result<u32> {
    use std::os::fd::AsRawFd;
    let mut uid: u32 = u32::MAX;
    let mut gid: u32 = u32::MAX;
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if rc != 0 {
        return Err(anyhow!("getpeereid failed"));
    }
    Ok(uid)
}

#[cfg(windows)]
pub fn serve_pipe() -> Result<()> {
    windows_pipe::serve()
}

#[cfg(windows)]
mod windows_pipe {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{
        GetLastError, LocalFree, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_sys::Win32::Storage::FileSystem::{
        FlushFileBuffers, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    pub fn serve() -> Result<()> {
        let name: Vec<u16> = OsStr::new(r"\\.\pipe\orangefs-agent")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SYSTEM and Administrators: full. Interactive users: 0x0012019b is
        // FILE_GENERIC_READ | FILE_WRITE_DATA | FILE_WRITE_EA |
        // FILE_WRITE_ATTRIBUTES, without FILE_CREATE_PIPE_INSTANCE, so a
        // user can talk to the agent but cannot serve a rogue instance.
        let sddl: Vec<u16> = OsStr::new("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let pipe = unsafe {
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut sd,
                std::ptr::null_mut(),
            ) == 0
            {
                return Err(anyhow!("pipe security descriptor failed"));
            }
            let mut sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            // FILE_FLAG_FIRST_PIPE_INSTANCE fails if another process already
            // created the name (pipe squatting). The single instance is kept
            // for the life of the service and reused with
            // DisconnectNamedPipe, so the name is never released.
            let pipe = CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                65536,
                65536,
                0,
                &mut sa,
            );
            LocalFree(sd as _);
            pipe
        };
        if pipe == INVALID_HANDLE_VALUE {
            return Err(anyhow!(
                "CreateNamedPipe failed; another process may own \\\\.\\pipe\\orangefs-agent"
            ));
        }
        loop {
            unsafe {
                let connected = ConnectNamedPipe(pipe, std::ptr::null_mut());
                if connected == 0 && GetLastError() != ERROR_PIPE_CONNECTED {
                    DisconnectNamedPipe(pipe);
                    continue;
                }
                let mut buf = vec![0u8; 65536];
                let mut read = 0u32;
                if ReadFile(pipe, buf.as_mut_ptr(), buf.len() as u32, &mut read, std::ptr::null_mut())
                    != 0
                {
                    let line = String::from_utf8_lossy(&buf[..read as usize]);
                    let req: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                    let resp = match identify_pipe_caller(pipe) {
                        Ok(caller) => {
                            crate::caller::set_caller(caller);
                            let resp = handle(&req);
                            crate::caller::clear_caller();
                            resp
                        }
                        Err(e) => serde_json::json!({
                            "jsonrpc":"2.0",
                            "error":{"code":-32001,"message": e.to_string()}
                        }),
                    }
                    .to_string()
                        + "\n";
                    let mut written = 0u32;
                    WriteFile(
                        pipe,
                        resp.as_ptr(),
                        resp.len() as u32,
                        &mut written,
                        std::ptr::null_mut(),
                    );
                    FlushFileBuffers(pipe);
                }
                DisconnectNamedPipe(pipe);
            }
        }
    }

    fn identify_pipe_caller(
        pipe: windows_sys::Win32::Foundation::HANDLE,
    ) -> Result<crate::caller::Caller> {
        use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
        use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
        use windows_sys::Win32::Security::{
            GetTokenInformation, LookupAccountSidW, RevertToSelf, TokenUser, TOKEN_QUERY,
            TOKEN_USER,
        };
        use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;
        use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

        unsafe {
            if ImpersonateNamedPipeClient(pipe) == 0 {
                return Err(anyhow!("could not impersonate the named-pipe caller"));
            }
            let mut token = std::ptr::null_mut();
            let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token);
            let result = if opened == 0 {
                Err(anyhow!("could not read the named-pipe caller token"))
            } else {
                let mut needed = 0u32;
                GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
                let mut buf = vec![0u8; needed as usize];
                if GetTokenInformation(
                    token,
                    TokenUser,
                    buf.as_mut_ptr() as *mut _,
                    needed,
                    &mut needed,
                ) == 0
                {
                    Err(anyhow!("TokenUser lookup failed"))
                } else {
                    let user = &*(buf.as_ptr() as *const TOKEN_USER);
                    let mut sid_text: *mut u16 = std::ptr::null_mut();
                    if ConvertSidToStringSidW(user.User.Sid, &mut sid_text) == 0 {
                        Err(anyhow!("caller SID conversion failed"))
                    } else {
                        let sid = wide_to_string(sid_text);
                        LocalFree(sid_text as _);
                        let mut name = vec![0u16; 256];
                        let mut name_len = name.len() as u32;
                        let mut domain = vec![0u16; 256];
                        let mut domain_len = domain.len() as u32;
                        let mut sid_type = 0i32;
                        if LookupAccountSidW(
                            std::ptr::null(),
                            user.User.Sid,
                            name.as_mut_ptr(),
                            &mut name_len,
                            domain.as_mut_ptr(),
                            &mut domain_len,
                            &mut sid_type,
                        ) == 0
                        {
                            Err(anyhow!("caller account lookup failed"))
                        } else {
                            Ok(crate::caller::Caller {
                                sid,
                                name: String::from_utf16_lossy(&name[..name_len as usize]),
                            })
                        }
                    }
                }
            };
            if !token.is_null() {
                CloseHandle(token);
            }
            RevertToSelf();
            result
        }
    }

    fn wide_to_string(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        unsafe {
            let mut len = 0usize;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
        }
    }
}

pub fn client_call(endpoint: &str, req: &Value) -> Result<Value> {
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;
        let mut stream = UnixStream::connect(endpoint)?;
        writeln!(stream, "{}", serde_json::to_string(req)?)?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    }
    #[cfg(windows)]
    {
        use std::io::{BufRead, BufReader, Write};
        let path = if endpoint.is_empty() {
            r"\\.\pipe\orangefs-agent"
        } else {
            endpoint
        };
        use std::os::windows::fs::OpenOptionsExt;
        // SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION: if a rogue
        // process served this pipe name it could identify the caller but
        // not impersonate it.
        const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
        const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
        let mut stream = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION)
            .open(path)?;
        writeln!(stream, "{}", serde_json::to_string(req)?)?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    }
}
