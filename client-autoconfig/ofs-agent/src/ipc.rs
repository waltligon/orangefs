//! Local JSON-RPC transport with caller authorization.
//! Unix: socket mode 0660, peer uid must be root or the socket owner.
//! Windows: named pipe `\\.\pipe\orangefs-agent`. SYSTEM and Administrators
//! have full access; Interactive users may read and write but not create
//! pipe instances. The agent creates the first instance and keeps it, so no
//! other process can own the name; remote clients are rejected.
//!
//! Both transports serve each connection on its own thread, with a read
//! deadline, so one caller that connects and never writes (or waits on an
//! interactive sign-in) cannot block other users. A caller may have at most
//! `MAX_PER_CALLER` requests in progress at once.

use crate::rpc::handle;
use anyhow::{anyhow, Result};
use serde_json::Value;
use std::collections::HashMap;
#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};
use std::sync::Mutex;

/// How long a connected caller has to send its request line.
pub const READ_TIMEOUT_MS: u32 = 10_000;
/// Requests one caller (Windows SID or Unix uid) may have in progress.
pub const MAX_PER_CALLER: usize = 2;
/// Largest request line accepted.
pub const MAX_REQUEST: usize = 64 * 1024;

static IN_FLIGHT: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);

/// Count a request for `key` while the guard lives; None when the caller
/// already has `MAX_PER_CALLER` requests running.
pub struct InFlight(String);

impl InFlight {
    pub fn try_new(key: &str) -> Option<Self> {
        let mut g = IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
        let map = g.get_or_insert_with(HashMap::new);
        let n = map.entry(key.to_string()).or_insert(0);
        if *n >= MAX_PER_CALLER {
            return None;
        }
        *n += 1;
        Some(InFlight(key.to_string()))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut g = IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(map) = g.as_mut() {
            if let Some(n) = map.get_mut(&self.0) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    map.remove(&self.0);
                }
            }
        }
    }
}

fn error_response(code: i32, message: &str) -> Value {
    serde_json::json!({"jsonrpc":"2.0","id": null,"error":{"code": code,"message": message}})
}

/// Parse one request line and run it for the caller already set on this
/// thread. Malformed input gets an error response; it never stops the server.
pub fn handle_line(line: &[u8]) -> Value {
    match serde_json::from_slice::<Value>(line.trim_ascii()) {
        Ok(req) => handle(&req),
        Err(_) => error_response(-32700, "parse error"),
    }
}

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
        let Ok(stream) = stream else { continue };
        std::thread::spawn(move || serve_unix_conn(stream, owner));
    }
    Ok(())
}

#[cfg(unix)]
fn serve_unix_conn(stream: std::os::unix::net::UnixStream, owner: u32) {
    use std::io::Read;
    let uid = match authorize_unix(&stream, owner) {
        Ok(uid) => uid,
        Err(e) => {
            let mut w = stream;
            let _ = writeln!(w, "{}", error_response(-32001, &e.to_string()));
            return;
        }
    };
    let Some(_slot) = InFlight::try_new(&format!("uid:{uid}")) else {
        let mut w = stream;
        let _ = writeln!(w, "{}", error_response(-32002, "too many requests in progress for this caller"));
        return;
    };
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(READ_TIMEOUT_MS as u64)));
    let Ok(reader_stream) = stream.try_clone() else { return };
    let mut reader = BufReader::new(reader_stream.take(MAX_REQUEST as u64));
    let mut line = Vec::new();
    match reader.read_until(b'\n', &mut line) {
        Ok(n) if n > 0 => {}
        _ => return,
    }
    // The agent runs as the socket owner; root callers are administrators.
    let me = crate::caller::current_caller();
    crate::caller::set_caller(crate::caller::Caller {
        sid: me.sid,
        name: me.name,
        admin: uid == 0,
    });
    let resp = handle_line(&line);
    crate::caller::clear_caller();
    let mut w = stream;
    let _ = writeln!(w, "{resp}");
}

#[cfg(unix)]
fn authorize_unix(stream: &std::os::unix::net::UnixStream, owner: u32) -> Result<u32> {
    let cred = peer_cred(stream)?;
    if cred == 0 || cred == owner {
        Ok(cred)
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
        CloseHandle, GetLastError, LocalFree, ERROR_BROKEN_PIPE, ERROR_IO_PENDING,
        ERROR_MORE_DATA, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_sys::Win32::Storage::FileSystem::{
        ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
        PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

    pub const PIPE_NAME: &str = r"\\.\pipe\orangefs-agent";
    /// Concurrent connections. Each has a read deadline, so a caller that
    /// opens many connections and stays silent holds them only briefly.
    pub const MAX_INSTANCES: u32 = 16;

    struct Owned(HANDLE);
    unsafe impl Send for Owned {}
    impl Drop for Owned {
        fn drop(&mut self) {
            unsafe {
                DisconnectNamedPipe(self.0);
                CloseHandle(self.0);
            }
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    fn create_instance(name: &[u16], first: bool) -> Result<HANDLE> {
        // SYSTEM and Administrators: full. Interactive users: 0x0012019b is
        // FILE_GENERIC_READ | FILE_WRITE_DATA | FILE_WRITE_EA |
        // FILE_WRITE_ATTRIBUTES, without FILE_CREATE_PIPE_INSTANCE, so a
        // user can talk to the agent but cannot serve a rogue instance.
        // OW (owner rights) lets the process that created the pipe add its
        // own further instances; for the service that is SYSTEM or
        // Administrators already, and it lets an unelevated test run serve.
        let sddl = wide("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;0x0012019b;;;IU)");
        unsafe {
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
            // FILE_FLAG_FIRST_PIPE_INSTANCE on the first instance fails if
            // another process already owns the name (pipe squatting). A new
            // instance is always created before a connected one is handed to
            // its worker, so the name is never released.
            let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
            if first {
                open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
            }
            let pipe = CreateNamedPipeW(
                name.as_ptr(),
                open_mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                MAX_INSTANCES,
                65536,
                65536,
                0,
                &mut sa,
            );
            LocalFree(sd as _);
            if pipe == INVALID_HANDLE_VALUE {
                return Err(anyhow!(
                    "CreateNamedPipe failed ({}); another process may own {PIPE_NAME}",
                    GetLastError()
                ));
            }
            Ok(pipe)
        }
    }

    /// Run one overlapped operation and wait for it. `timeout_ms` of
    /// INFINITE waits forever. Returns bytes transferred.
    unsafe fn overlapped_io(
        pipe: HANDLE,
        timeout_ms: u32,
        start: impl FnOnce(*mut OVERLAPPED) -> i32,
    ) -> std::result::Result<u32, u32> {
        let event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
        if event.is_null() {
            return Err(GetLastError());
        }
        let mut ov: OVERLAPPED = std::mem::zeroed();
        ov.hEvent = event;
        let ok = start(&mut ov);
        let mut err = if ok == 0 { GetLastError() } else { 0 };
        if ok == 0 && err == ERROR_IO_PENDING {
            if WaitForSingleObject(event, timeout_ms) != WAIT_OBJECT_0 {
                CancelIoEx(pipe, &ov);
                let mut n = 0u32;
                GetOverlappedResult(pipe, &ov, &mut n, 1);
                CloseHandle(event);
                return Err(windows_sys::Win32::Foundation::WAIT_TIMEOUT);
            }
            err = 0;
        }
        let mut n = 0u32;
        let result = if err != 0 && err != ERROR_MORE_DATA && err != ERROR_PIPE_CONNECTED {
            Err(err)
        } else if err == ERROR_PIPE_CONNECTED {
            Ok(0)
        } else if GetOverlappedResult(pipe, &ov, &mut n, 0) == 0 {
            let e = GetLastError();
            if e == ERROR_MORE_DATA {
                Ok(n)
            } else {
                Err(e)
            }
        } else {
            Ok(n)
        };
        CloseHandle(event);
        result
    }

    pub fn serve() -> Result<()> {
        let name = wide(PIPE_NAME);
        let mut next = create_instance(&name, true)?;
        loop {
            let pipe = next;
            let connected = unsafe {
                overlapped_io(pipe, INFINITE, |ov| ConnectNamedPipe(pipe, ov))
            };
            // Keep the name owned before handing this instance off. When all
            // instances are busy, wait for one to finish.
            next = loop {
                match create_instance(&name, false) {
                    Ok(h) => break h,
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
                }
            };
            let owned = Owned(pipe);
            if connected.is_err() {
                drop(owned);
                continue;
            }
            std::thread::spawn(move || serve_conn(owned));
        }
    }

    fn read_request(pipe: HANDLE) -> std::result::Result<Vec<u8>, String> {
        let deadline = std::time::Instant::now()
            + std::time::Duration::from_millis(READ_TIMEOUT_MS as u64);
        let mut buf = vec![0u8; MAX_REQUEST];
        let mut total = 0usize;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err("request timed out".into());
            }
            let ptr = unsafe { buf.as_mut_ptr().add(total) };
            let room = (buf.len() - total) as u32;
            let n = unsafe {
                overlapped_io(pipe, left.as_millis() as u32, |ov| {
                    ReadFile(pipe, ptr, room, std::ptr::null_mut(), ov)
                })
            }
            .map_err(|e| format!("read failed ({e})"))?;
            if n == 0 {
                break;
            }
            total += n as usize;
            if buf[..total].contains(&b'\n') {
                break;
            }
            if total == buf.len() {
                return Err("request too large".into());
            }
        }
        buf.truncate(total);
        Ok(buf)
    }

    fn write_all(pipe: HANDLE, data: &[u8]) -> bool {
        let mut off = 0usize;
        while off < data.len() {
            let ptr = unsafe { data.as_ptr().add(off) };
            let len = (data.len() - off) as u32;
            match unsafe {
                overlapped_io(pipe, READ_TIMEOUT_MS, |ov| {
                    WriteFile(pipe, ptr, len, std::ptr::null_mut(), ov)
                })
            } {
                Ok(0) | Err(_) => return false,
                Ok(n) => off += n as usize,
            }
        }
        true
    }

    fn serve_conn(conn: Owned) {
        let pipe = conn.0;
        // Count the connection against its caller before reading, so a
        // caller that opens connections and stays silent holds at most
        // MAX_PER_CALLER of them. Impersonation needs a read first, so the
        // early key comes from the client process token; the authoritative
        // identity is still the impersonated one below.
        let early = match client_process_sid(pipe) {
            Some(sid) => match InFlight::try_new(&sid) {
                Some(slot) => Some(slot),
                None => {
                    reply(pipe, &error_response(-32002, "too many requests in progress for this caller"));
                    return;
                }
            },
            None => None,
        };
        let request = match read_request(pipe) {
            Ok(r) if !r.is_empty() => r,
            _ => return,
        };
        let resp = match identify_pipe_caller(pipe) {
            Ok(caller) => {
                let late = if early.is_none() { InFlight::try_new(&caller.sid) } else { None };
                if early.is_some() || late.is_some() {
                    crate::caller::set_caller(caller);
                    let resp = handle_line(&request);
                    crate::caller::clear_caller();
                    resp
                } else {
                    error_response(-32002, "too many requests in progress for this caller")
                }
            }
            Err(e) => error_response(-32001, &e.to_string()),
        };
        reply(pipe, &resp);
        drop(early);
    }

    fn reply(pipe: HANDLE, resp: &Value) {
        let text = resp.to_string() + "\n";
        if write_all(pipe, text.as_bytes()) {
            // Let the client read the reply before the instance is
            // disconnected (which discards unread data). Wait for it to
            // close its end, bounded so a client that never reads cannot
            // hold this thread. FlushFileBuffers could block forever.
            let mut b = [0u8; 1];
            let _ = unsafe {
                overlapped_io(pipe, 5_000, |ov| {
                    ReadFile(pipe, b.as_mut_ptr(), 1, std::ptr::null_mut(), ov)
                })
            };
        }
        let _ = ERROR_BROKEN_PIPE;
    }

    /// User SID of the process at the other end of the pipe, from its
    /// process token. Used only to count connections per caller.
    fn client_process_sid(pipe: HANDLE) -> Option<String> {
        use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
        use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
        use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        unsafe {
            let mut pid = 0u32;
            if GetNamedPipeClientProcessId(pipe, &mut pid) == 0 || pid == 0 {
                return None;
            }
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                return None;
            }
            let mut token = std::ptr::null_mut();
            let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token);
            CloseHandle(process);
            if opened == 0 {
                return None;
            }
            let mut needed = 0u32;
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
            let mut buf = vec![0u8; needed as usize];
            let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr() as *mut _, needed, &mut needed);
            CloseHandle(token);
            if ok == 0 {
                return None;
            }
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut text: *mut u16 = std::ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
                return None;
            }
            let sid = wide_to_string(text);
            LocalFree(text as _);
            Some(sid)
        }
    }

    fn token_is_admin(token: HANDLE) -> bool {
        use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
        use windows_sys::Win32::Security::CheckTokenMembership;
        // Membership counts only when the Administrators group is enabled in
        // the token, which means an elevated caller under UAC.
        let text = wide("S-1-5-32-544");
        unsafe {
            let mut sid = std::ptr::null_mut();
            if ConvertStringSidToSidW(text.as_ptr(), &mut sid) == 0 {
                return false;
            }
            let mut member = 0i32;
            let ok = CheckTokenMembership(token, sid, &mut member);
            LocalFree(sid as _);
            ok != 0 && member != 0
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
                                admin: token_is_admin(token),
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
        use std::os::windows::fs::OpenOptionsExt;
        let path = if endpoint.is_empty() {
            r"\\.\pipe\orangefs-agent"
        } else {
            endpoint
        };
        // SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION: if a rogue
        // process served this pipe name it could identify the caller but
        // not impersonate it.
        const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
        const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
        const ERROR_PIPE_BUSY: i32 = 231;
        let mut tries = 0;
        let mut stream = loop {
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .security_qos_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION)
                .open(path)
            {
                Ok(s) => break s,
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && tries < 50 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Err(e) => return Err(e.into()),
            }
        };
        writeln!(stream, "{}", serde_json::to_string(req)?)?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    }
}
