use std::io;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::paths::Context as AppContext;
use crate::protocol::{Request, Response};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(1);
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const WATCH_IO_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchEvent {
    Changed(u64),
    Timeout(u64),
}

pub fn send(ctx: &AppContext, request: &Request) -> Result<Response> {
    send_timeout(ctx, request, DEFAULT_TIMEOUT)
}

pub fn send_timeout(ctx: &AppContext, request: &Request, timeout: Duration) -> Result<Response> {
    let deadline = Instant::now() + timeout;
    let mut client = WatchClient::connect_deadline(ctx, deadline)?;
    client.request_deadline(request, deadline)
}

pub fn ping(ctx: &AppContext) -> Result<()> {
    match send(ctx, &Request::Ping)? {
        Response::Ok { .. } => Ok(()),
        Response::Error { message } => bail!("{message}"),
    }
}

pub fn notify(ctx: &AppContext, provider: String, payload: serde_json::Value) -> Result<()> {
    match send(
        ctx,
        &Request::Notify {
            provider,
            payload,
            persistent: false,
        },
    )? {
        Response::Ok { .. } => Ok(()),
        Response::Error { message } => bail!("{message}"),
    }
}

pub fn list(
    ctx: &AppContext,
    resumable: bool,
    idle_ms: Option<u64>,
) -> Result<Vec<crate::store::ListedSession>> {
    match send(ctx, &Request::List { resumable, idle_ms })? {
        Response::Ok { sessions, .. } => Ok(sessions.unwrap_or_default()),
        Response::Error { message } => bail!("{message}"),
    }
}

pub fn list_all(ctx: &AppContext) -> Result<Vec<crate::store::ListedSession>> {
    match send(ctx, &Request::ListAll)? {
        Response::Ok { sessions, .. } => Ok(sessions.unwrap_or_default()),
        Response::Error { message } => bail!("{message}"),
    }
}

pub fn list_stored(ctx: &AppContext) -> Result<Vec<crate::store::ListedSession>> {
    match send(ctx, &Request::ListStored)? {
        Response::Ok { sessions, .. } => Ok(sessions.unwrap_or_default()),
        Response::Error { message } => bail!("{message}"),
    }
}

pub fn stats(ctx: &AppContext) -> Result<Vec<crate::store::ProviderStats>> {
    match send(ctx, &Request::Stats)? {
        Response::Ok { stats, .. } => Ok(stats.unwrap_or_default()),
        Response::Error { message } => bail!("{message}"),
    }
}

pub fn remove(ctx: &AppContext, provider: &str, session_id: &str, manual: bool) -> Result<()> {
    let request = Request::Remove {
        provider: provider.to_string(),
        session_id: session_id.to_string(),
        manual,
    };
    match send(ctx, &request)? {
        Response::Ok { .. } => Ok(()),
        Response::Error { message } => bail!("{message}"),
    }
}

pub fn memo(ctx: &AppContext, provider: &str, session_id: &str, memo: &str) -> Result<()> {
    let request = Request::Memo {
        provider: provider.to_string(),
        session_id: session_id.to_string(),
        memo: memo.to_string(),
    };
    match send(ctx, &request)? {
        Response::Ok { .. } => Ok(()),
        Response::Error { message } => bail!("{message}"),
    }
}

/// Persistent non-blocking client connection used by `wait`, `new --wait`,
/// `tui`, and one-shot IPC requests without spawning helper threads.
pub struct WatchClient {
    stream: Transport,
    buf: Vec<u8>,
}

impl WatchClient {
    pub fn connect(ctx: &AppContext, timeout: Duration) -> Result<Self> {
        Self::connect_deadline(ctx, Instant::now() + timeout)
    }

    fn connect_deadline(ctx: &AppContext, deadline: Instant) -> Result<Self> {
        let stream = Transport::connect(ctx, deadline)?;
        Ok(Self {
            stream,
            buf: Vec::new(),
        })
    }

    pub fn request(&mut self, request: &Request, timeout: Duration) -> Result<Response> {
        self.request_deadline(request, Instant::now() + timeout)
    }

    fn request_deadline(&mut self, request: &Request, deadline: Instant) -> Result<Response> {
        let mut payload = serde_json::to_vec(request).context("encode IPC request")?;
        payload.push(b'\n');
        self.stream
            .write_all_deadline(&payload, deadline)
            .context("failed to write to agent-berth IPC channel")?;
        let line = read_line_deadline(
            &mut self.stream,
            &mut self.buf,
            MAX_RESPONSE_BYTES,
            deadline,
        )
        .context("failed to read agent-berth IPC response")?;
        if line.trim().is_empty() {
            bail!("agent-berth server closed the IPC channel");
        }
        serde_json::from_str(&line).context("invalid agent-berth IPC response")
    }

    pub fn list_stored(&mut self) -> Result<(Vec<crate::store::ListedSession>, Option<u64>)> {
        match self.request(&Request::ListStored, DEFAULT_TIMEOUT)? {
            Response::Ok { sessions, seq, .. } => Ok((sessions.unwrap_or_default(), seq)),
            Response::Error { message } => bail!("{message}"),
        }
    }

    pub fn watch(&mut self, since: Option<u64>, timeout: Duration) -> Result<WatchEvent> {
        let timeout_ms = Some(timeout.as_millis().min(u64::MAX as u128) as u64);
        let io_timeout = timeout.saturating_add(WATCH_IO_GRACE);
        match self.request(&Request::Watch { since, timeout_ms }, io_timeout)? {
            Response::Ok {
                seq: Some(seq),
                changed: Some(true),
                ..
            } => Ok(WatchEvent::Changed(seq)),
            Response::Ok {
                seq: Some(seq),
                changed: Some(false) | None,
                ..
            } => Ok(WatchEvent::Timeout(seq)),
            Response::Ok { .. } => bail!("invalid watch response from agent-berth server"),
            Response::Error { message } => bail!("{message}"),
        }
    }
}

fn read_line_deadline(
    stream: &mut Transport,
    buf: &mut Vec<u8>,
    max_bytes: usize,
    deadline: Instant,
) -> Result<String> {
    if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
        if pos + 1 > max_bytes {
            bail!("IPC response exceeded {max_bytes} bytes");
        }
        let line: Vec<u8> = buf.drain(..=pos).collect();
        return String::from_utf8(line).context("IPC response is not valid UTF-8");
    }
    let mut chunk = [0u8; 8192];
    loop {
        if buf.len() >= max_bytes {
            bail!("IPC response exceeded {max_bytes} bytes");
        }
        let cap = (max_bytes - buf.len() + 1).min(chunk.len());
        let read = stream.read_some_deadline(&mut chunk[..cap], deadline)?;
        if read == 0 {
            if buf.is_empty() {
                bail!("agent-berth server closed the IPC channel");
            }
            let line = std::mem::take(buf);
            return String::from_utf8(line).context("IPC response is not valid UTF-8");
        }
        let start = buf.len();
        buf.extend_from_slice(&chunk[..read]);
        if let Some(rel) = buf[start..].iter().position(|&b| b == b'\n') {
            let pos = start + rel;
            if pos + 1 > max_bytes {
                bail!("IPC response exceeded {max_bytes} bytes");
            }
            let line: Vec<u8> = buf.drain(..=pos).collect();
            return String::from_utf8(line).context("IPC response is not valid UTF-8");
        }
        if buf.len() > max_bytes {
            bail!("IPC response exceeded {max_bytes} bytes");
        }
    }
}

#[cfg(unix)]
pub fn bind_unix(ctx: &AppContext) -> Result<std::os::unix::net::UnixListener> {
    let path = ctx.socket_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _ = std::fs::remove_file(&path);
    let listener = std::os::unix::net::UnixListener::bind(&path)
        .with_context(|| format!("bind unix socket {}", path.display()))?;
    listener
        .set_nonblocking(true)
        .context("set unix listener nonblocking")?;
    Ok(listener)
}

#[cfg(unix)]
struct Transport(std::os::unix::net::UnixStream);

#[cfg(unix)]
impl Transport {
    fn connect(ctx: &AppContext, deadline: Instant) -> Result<Self> {
        use std::io::ErrorKind;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::net::UnixStream;

        let path = ctx.socket_path();
        let path_bytes = path.as_os_str().as_bytes();
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        if path_bytes.len() >= addr.sun_path.len() {
            bail!("unix socket path is too long: {}", path.display());
        }
        for (dst, &src) in addr.sun_path.iter_mut().zip(path_bytes.iter()) {
            *dst = src as libc::c_char;
        }
        let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path_bytes.len() + 1)
            as libc::socklen_t;
        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "ios"
        ))]
        {
            addr.sun_len = addr_len as u8;
        }

        let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error()).context("create unix socket");
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        set_cloexec_and_nonblocking(fd.as_raw_fd())?;

        loop {
            let ret = unsafe {
                libc::connect(
                    fd.as_raw_fd(),
                    (&raw const addr).cast::<libc::sockaddr>(),
                    addr_len,
                )
            };
            if ret == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EINPROGRESS) => {
                    poll_fd(fd.as_raw_fd(), libc::POLLOUT, deadline)
                        .context("failed to connect to agent-berth IPC channel")?;
                    let mut so_err: libc::c_int = 0;
                    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                    let opt = unsafe {
                        libc::getsockopt(
                            fd.as_raw_fd(),
                            libc::SOL_SOCKET,
                            libc::SO_ERROR,
                            (&raw mut so_err).cast(),
                            &raw mut len,
                        )
                    };
                    if opt < 0 {
                        return Err(io::Error::last_os_error())
                            .context("failed to connect to agent-berth IPC channel");
                    }
                    if so_err != 0 {
                        return Err(io::Error::from_raw_os_error(so_err))
                            .context("failed to connect to agent-berth IPC channel");
                    }
                    break;
                }
                Some(libc::EAGAIN) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(io::Error::new(
                            ErrorKind::TimedOut,
                            "timed out connecting to agent-berth IPC channel",
                        ))
                        .context("failed to connect to agent-berth IPC channel");
                    }
                    std::thread::sleep(Duration::from_millis(5).min(remaining));
                }
                _ => return Err(err).context("failed to connect to agent-berth IPC channel"),
            }
        }
        Ok(Self(UnixStream::from(fd)))
    }

    fn write_all_deadline(&mut self, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
        use std::io::Write;
        use std::os::fd::AsRawFd;

        while !bytes.is_empty() {
            match self.0.write(bytes) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write whole IPC request",
                    ));
                }
                Ok(n) => bytes = &bytes[n..],
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    poll_fd(self.0.as_raw_fd(), libc::POLLOUT, deadline)?;
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    fn read_some_deadline(&mut self, buf: &mut [u8], deadline: Instant) -> io::Result<usize> {
        use std::io::Read;
        use std::os::fd::AsRawFd;

        loop {
            match self.0.read(buf) {
                Ok(n) => return Ok(n),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    poll_fd(self.0.as_raw_fd(), libc::POLLIN, deadline)?;
                }
                Err(err) => return Err(err),
            }
        }
    }
}

#[cfg(unix)]
fn set_cloexec_and_nonblocking(fd: libc::c_int) -> io::Result<()> {
    unsafe {
        let fd_flags = libc::fcntl(fd, libc::F_GETFD);
        if fd_flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
        let fl_flags = libc::fcntl(fd, libc::F_GETFL);
        if fl_flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETFL, fl_flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn poll_fd(fd: libc::c_int, events: libc::c_short, deadline: Instant) -> io::Result<()> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting on agent-berth IPC channel",
            ));
        }
        let ms = remaining.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let ret = unsafe { libc::poll(&raw mut pfd, 1, ms) };
        if ret > 0 {
            return Ok(());
        }
        if ret == 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting on agent-berth IPC channel",
            ));
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

#[cfg(windows)]
pub fn windows_pipe_path(ctx: &AppContext) -> Result<widestring::U16CString> {
    let raw = format!(r"\\.\pipe\{}", ctx.pipe_name());
    widestring::U16CString::from_str(&raw)
        .map_err(|err| anyhow::anyhow!("encode named pipe path: {err}"))
}

#[cfg(windows)]
pub struct OwnedSecurityDescriptor(*mut core::ffi::c_void);

#[cfg(windows)]
impl OwnedSecurityDescriptor {
    pub fn as_ptr(&self) -> *mut core::ffi::c_void {
        self.0
    }
}

#[cfg(windows)]
impl Drop for OwnedSecurityDescriptor {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::LocalFree(self.0);
            }
        }
    }
}

#[cfg(windows)]
pub fn pipe_security_descriptor() -> Result<OwnedSecurityDescriptor> {
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };

    let sid = current_user_sid().context("current user SID")?;
    let sddl = format!("D:(A;;GA;;;SY)(A;;GA;;;S-1-5-32-544)(A;;GA;;;{sid})");
    let wide = widestring::U16CString::from_str(&sddl)
        .map_err(|err| anyhow::anyhow!("encode pipe security descriptor: {err}"))?;
    let mut sd = std::ptr::null_mut();
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide.as_ptr(),
            SDDL_REVISION_1,
            &raw mut sd,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error()).context("named pipe security descriptor");
    }
    Ok(OwnedSecurityDescriptor(sd))
}

#[cfg(windows)]
fn current_user_sid() -> Result<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error()).context("OpenProcessToken");
        }
        let mut len = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len);
        let mut buffer = vec![0u8; len as usize];
        let ok = GetTokenInformation(token, TokenUser, buffer.as_mut_ptr().cast(), len, &mut len);
        CloseHandle(token);
        if ok == 0 {
            return Err(io::Error::last_os_error()).context("GetTokenInformation");
        }
        let user = std::ptr::read_unaligned(buffer.as_ptr() as *const TOKEN_USER);
        let mut sid_text: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut sid_text) == 0 {
            return Err(io::Error::last_os_error()).context("ConvertSidToStringSidW");
        }
        let mut end = 0;
        while *sid_text.add(end) != 0 {
            end += 1;
        }
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(sid_text, end));
        LocalFree(sid_text as HLOCAL);
        Ok(sid)
    }
}

#[cfg(windows)]
struct Transport {
    handle: windows_sys::Win32::Foundation::HANDLE,
    event: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Drop for Transport {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.event);
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

#[cfg(windows)]
impl Transport {
    fn connect(ctx: &AppContext, deadline: Instant) -> Result<Self> {
        use windows_sys::Win32::Foundation::{
            CloseHandle, ERROR_PIPE_BUSY, GENERIC_READ, GENERIC_WRITE, GetLastError,
            INVALID_HANDLE_VALUE,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
        };
        use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
        use windows_sys::Win32::System::Threading::CreateEventW;

        let wide = windows_pipe_path(ctx)?;
        let handle = loop {
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    std::ptr::null_mut(),
                )
            };
            if handle != INVALID_HANDLE_VALUE {
                break handle;
            }
            let err_code = unsafe { GetLastError() };
            if err_code == ERROR_PIPE_BUSY {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    bail!("timed out connecting to agent-berth IPC channel");
                }
                let wait_ms = remaining.as_millis().clamp(1, (u32::MAX - 1) as u128) as u32;
                let ok = unsafe { WaitNamedPipeW(wide.as_ptr(), wait_ms) };
                if ok == 0 {
                    let wait_err = io::Error::last_os_error();
                    if Instant::now() >= deadline {
                        bail!("timed out connecting to agent-berth IPC channel");
                    }
                    return Err(wait_err).context("failed to connect to agent-berth IPC channel");
                }
                continue;
            }
            return Err(io::Error::from_raw_os_error(err_code as i32))
                .context("failed to connect to agent-berth IPC channel");
        };
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event.is_null() {
            let err = io::Error::last_os_error();
            unsafe {
                CloseHandle(handle);
            }
            return Err(err).context("create named pipe event");
        }
        Ok(Self { handle, event })
    }

    fn write_all_deadline(&mut self, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
        use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, GetLastError};
        use windows_sys::Win32::Storage::FileSystem::WriteFile;
        use windows_sys::Win32::System::IO::OVERLAPPED;
        use windows_sys::Win32::System::Threading::ResetEvent;

        while !bytes.is_empty() {
            unsafe {
                ResetEvent(self.event);
            }
            let mut overlapped = OVERLAPPED {
                hEvent: self.event,
                ..Default::default()
            };
            let len = bytes.len().min(u32::MAX as usize) as u32;
            let mut written = 0u32;
            let ok = unsafe {
                WriteFile(
                    self.handle,
                    bytes.as_ptr(),
                    len,
                    &raw mut written,
                    &raw mut overlapped,
                )
            };
            if ok == 0 {
                let code = unsafe { GetLastError() };
                if code != ERROR_IO_PENDING {
                    return Err(io::Error::from_raw_os_error(code as i32));
                }
                written = self.wait_overlapped(&mut overlapped, deadline)?;
            }
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write whole IPC request",
                ));
            }
            bytes = &bytes[written as usize..];
        }
        Ok(())
    }

    fn read_some_deadline(&mut self, buf: &mut [u8], deadline: Instant) -> io::Result<usize> {
        use windows_sys::Win32::Foundation::{
            ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_PIPE_NOT_CONNECTED, GetLastError,
        };
        use windows_sys::Win32::Storage::FileSystem::ReadFile;
        use windows_sys::Win32::System::IO::OVERLAPPED;
        use windows_sys::Win32::System::Threading::ResetEvent;

        unsafe {
            ResetEvent(self.event);
        }
        let mut overlapped = OVERLAPPED {
            hEvent: self.event,
            ..Default::default()
        };
        let len = buf.len().min(u32::MAX as usize) as u32;
        let mut read = 0u32;
        let ok = unsafe {
            ReadFile(
                self.handle,
                buf.as_mut_ptr(),
                len,
                &raw mut read,
                &raw mut overlapped,
            )
        };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            if matches!(code, ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED) {
                return Ok(0);
            }
            if code != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(code as i32));
            }
            match self.wait_overlapped(&mut overlapped, deadline) {
                Ok(n) => read = n,
                Err(err)
                    if matches!(
                        err.raw_os_error(),
                        Some(c)
                            if c == ERROR_BROKEN_PIPE as i32
                                || c == ERROR_PIPE_NOT_CONNECTED as i32
                    ) =>
                {
                    return Ok(0);
                }
                Err(err) => return Err(err),
            }
        }
        Ok(read as usize)
    }

    fn wait_overlapped(
        &mut self,
        overlapped: &mut windows_sys::Win32::System::IO::OVERLAPPED,
        deadline: Instant,
    ) -> io::Result<u32> {
        use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult};
        use windows_sys::Win32::System::Threading::WaitForSingleObject;

        let remaining = deadline.saturating_duration_since(Instant::now());
        let ms = remaining.as_millis().min((u32::MAX - 1) as u128) as u32;
        let wait = unsafe { WaitForSingleObject(self.event, ms) };
        let mut transferred = 0u32;
        match wait {
            WAIT_OBJECT_0 => {
                let ok = unsafe {
                    GetOverlappedResult(self.handle, overlapped, &raw mut transferred, 1)
                };
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(transferred)
            }
            WAIT_TIMEOUT => {
                unsafe {
                    CancelIoEx(self.handle, overlapped);
                    let _ = GetOverlappedResult(self.handle, overlapped, &raw mut transferred, 1);
                }
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting on agent-berth IPC channel",
                ))
            }
            _ => Err(io::Error::last_os_error()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[cfg(unix)]
    #[test]
    fn send_timeout_expires_when_server_accepts_but_never_replies() {
        use std::os::unix::net::UnixListener;

        let root = tempdir().unwrap();
        let ctx = AppContext::for_test(root.path(), &root.path().join("agent-berth"));
        std::fs::create_dir_all(ctx.socket_path().parent().unwrap()).unwrap();
        let _listener = UnixListener::bind(ctx.socket_path()).unwrap();

        let start = Instant::now();
        let err = send_timeout(&ctx, &Request::Ping, Duration::from_millis(150)).unwrap_err();
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(100) && elapsed < Duration::from_secs(2),
            "unexpected timeout duration: {elapsed:?} ({err:#})"
        );
    }

    #[cfg(unix)]
    #[test]
    fn client_rejects_oversized_response_without_newline() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let root = tempdir().unwrap();
        let ctx = AppContext::for_test(root.path(), &root.path().join("agent-berth"));
        std::fs::create_dir_all(ctx.socket_path().parent().unwrap()).unwrap();
        let listener = UnixListener::bind(ctx.socket_path()).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0u8; 256];
            let _ = stream.read(&mut req);
            let chunk = vec![b'x'; 64 * 1024];
            for _ in 0..300 {
                if stream.write_all(&chunk).is_err() {
                    break;
                }
            }
        });

        let err = send_timeout(&ctx, &Request::Ping, Duration::from_secs(2)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("exceeded"), "{msg}");
        let _ = server.join();
    }
}
