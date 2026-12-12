//! herdr-core (`hc`) terminals: a tmux-like host reached through its CLI
//! and its JSON-RPC socket, which discovery connects to directly so polling
//! never starts a core.
#[cfg(unix)]
use std::io::{BufRead, BufReader};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use crate::host::Host;
use crate::tmux::Pane;

/// The CLI's names on `PATH`: the binary first, so an unrelated `hc` never
/// shadows it, then the `hc` link its installers create (Windows gets only
/// `hc.exe`).
const CLI_NAMES: [&str; 2] = ["herdr-core", "hc"];
const RPC_TIMEOUT: Duration = Duration::from_secs(5);
/// `hc send` waits out a human's unfinished draft (`draft_wait`, default
/// 60s) before typing; cap the wait so a stuck draft cannot hang a caller.
const SEND_TIMEOUT: Duration = Duration::from_secs(75);
const TRANSCRIPT_LINES: &str = "10000";

fn cli() -> Option<(&'static str, PathBuf)> {
    CLI_NAMES
        .iter()
        .find_map(|name| crate::paths::find_executable(name).map(|path| (*name, path)))
}

pub fn available() -> bool {
    cli().is_some()
}

/// The CLI's name as a shell word, for the command strings that shells run.
pub fn cli_name() -> &'static str {
    cli().map_or(CLI_NAMES[0], |(name, _)| name)
}

/// Whether this process runs inside an hc terminal.
pub fn inside() -> bool {
    std::env::var_os("HC_TERMINAL_ID").is_some_and(|value| !value.is_empty())
}

/// `HC_SESSION`, or `default` like hc.
fn session_name() -> String {
    std::env::var("HC_SESSION")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "default".into())
}

/// The core's socket, resolved like hc itself: `HC_SOCKET`, else `socket`
/// in its config.toml, else `<runtime>/herdr-core/<session>.sock`, where the
/// runtime dir is `XDG_RUNTIME_DIR`, else `/run/user/<uid>` when it exists,
/// else the state directory (macOS, and logins without a runtime dir).
#[cfg(unix)]
fn socket() -> Option<PathBuf> {
    Some(socket_path(
        crate::paths::env_path("HC_SOCKET"),
        config_socket().map(PathBuf::from),
        &session_name(),
        runtime_dir(),
        state_dir(),
    ))
}

#[cfg(unix)]
fn socket_path(
    hc_socket: Option<PathBuf>,
    config_socket: Option<PathBuf>,
    session: &str,
    runtime: Option<PathBuf>,
    state_home: PathBuf,
) -> PathBuf {
    hc_socket.or(config_socket).unwrap_or_else(|| {
        let state = state_home.join("herdr-core").join(session);
        runtime
            .map(|dir| dir.join("herdr-core"))
            .unwrap_or(state)
            .join(format!("{session}.sock"))
    })
}

#[cfg(unix)]
fn runtime_dir() -> Option<PathBuf> {
    if let Some(dir) = crate::paths::env_path("XDG_RUNTIME_DIR") {
        return Some(dir);
    }
    let dir = PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }));
    dir.is_dir().then_some(dir)
}

#[cfg(unix)]
fn state_dir() -> PathBuf {
    crate::paths::env_path("XDG_STATE_HOME").unwrap_or_else(|| {
        crate::paths::home_dir()
            .unwrap_or_else(|_| "/".into())
            .join(".local/state")
    })
}

/// The core's pipe, resolved like hc itself: the socket the enclosing
/// terminal reports, `HC_SOCKET`, `socket` in its config.toml, the live pipe
/// named for this session, else `herdr-core-<user>-<session>.sock`.
#[cfg(windows)]
fn socket_name() -> Option<String> {
    for key in ["HC_TERMINAL_SOCKET", "HC_SOCKET"] {
        if let Some(path) = crate::paths::env_path(key) {
            return Some(pipe_name(&path.display().to_string()));
        }
    }
    if let Some(socket) = config_socket() {
        return Some(pipe_name(&socket));
    }
    let session = session_name();
    let user = std::env::var("USERNAME")
        .ok()
        .filter(|value| !value.is_empty());
    pick_pipe(&live_pipes(&session), user.as_deref(), &session)
}

/// A pipe path as the bare name, the way `\\.\pipe\name` reads.
#[cfg(windows)]
fn pipe_name(path: &str) -> String {
    const PREFIX: &str = r"\\.\pipe\";
    match path.get(..PREFIX.len()) {
        Some(start) if start.eq_ignore_ascii_case(PREFIX) => path[PREFIX.len()..].to_string(),
        _ => path.to_string(),
    }
}

/// Pipes of the live cores for `session`; a finished core leaves none behind.
#[cfg(windows)]
fn live_pipes(session: &str) -> Vec<String> {
    let suffix = format!("-{session}.sock");
    let mut names: Vec<String> = std::fs::read_dir(r"\\.\pipe\")
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| name.starts_with("herdr-core-") && name.ends_with(&suffix))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// The pipe to use: the live one named after this user and session, whatever
/// its casing, else the derived name. Another user's pipe is never adopted:
/// `\.\pipe\` is machine-global, and that core is not ours to drive.
#[cfg(windows)]
fn pick_pipe(live: &[String], user: Option<&str>, session: &str) -> Option<String> {
    let derived = user.map(|user| format!("herdr-core-{user}-{session}.sock"));
    if let Some(derived) = derived.as_ref()
        && let Some(own) = live.iter().find(|name| name.eq_ignore_ascii_case(derived))
    {
        return Some(own.clone());
    }
    derived
}

/// `socket = "..."` from hc's config.toml, read minimally: the one top-level
/// key, quoted, possibly with a trailing comment.
fn config_socket() -> Option<String> {
    let text = std::fs::read_to_string(config_file()).ok()?;
    config_socket_from(&text)
}

#[cfg(unix)]
fn config_file() -> PathBuf {
    crate::paths::env_path("XDG_CONFIG_HOME")
        .unwrap_or_else(|| {
            crate::paths::home_dir()
                .unwrap_or_else(|_| "/".into())
                .join(".config")
        })
        .join("herdr-core")
        .join("config.toml")
}

#[cfg(windows)]
fn config_file() -> PathBuf {
    crate::paths::env_path("APPDATA")
        .unwrap_or_else(|| {
            crate::paths::home_dir()
                .unwrap_or_else(|_| "C:/".into())
                .join("AppData")
                .join("Roaming")
        })
        .join("herdr-core")
        .join("config.toml")
}

fn config_socket_from(text: &str) -> Option<String> {
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("socket") else {
            continue;
        };
        let Some(value) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let value = value.trim();
        for quote in ['"', '\''] {
            if let Some(inner) = value.strip_prefix(quote)
                && let Some(end) = inner.find(quote)
            {
                return Some(inner[..end].to_string());
            }
        }
    }
    None
}

#[derive(Debug, Deserialize)]
struct ListResult {
    terminals: Vec<Terminal>,
}

#[derive(Debug, Deserialize)]
struct Terminal {
    address: String,
    state: String,
    pid: u32,
    cwd: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    foreground: Option<Foreground>,
}

#[derive(Debug, Deserialize)]
struct Foreground {
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    name: String,
}

impl Terminal {
    /// The terminal as a pane: its root program's pid (the agent descends
    /// from it, as a pane's shell in tmux), the foreground program's directory,
    /// and a display name.
    fn to_pane(&self) -> Pane {
        let foreground = self.foreground.as_ref();
        let path = foreground
            .map(|front| front.cwd.clone())
            .filter(|cwd| !cwd.is_empty())
            .unwrap_or_else(|| self.cwd.clone());
        let window_name = std::iter::once(self.title.trim())
            .chain(self.name.as_deref().map(str::trim))
            .chain(foreground.map(|front| front.name.trim()))
            .find(|text| !text.is_empty())
            .unwrap_or(&self.address)
            .to_string();
        Pane {
            id: self.address.clone(),
            pid: self.pid,
            session: "herdr".into(),
            window: self.address.clone(),
            window_name,
            path,
            host: Host::Herdr,
        }
    }
}

/// Live local terminals as panes. Finished terminals carry dead pids that
/// pid reuse could match to the wrong session, and remote terminals' pids
/// belong to another host, so neither is listed.
pub fn list_panes() -> Result<Vec<Pane>> {
    parse_list(rpc("terminal.list", serde_json::json!({}))?)
}

fn parse_list(result: serde_json::Value) -> Result<Vec<Pane>> {
    let listed: ListResult =
        serde_json::from_value(result).context("herdr-core terminal.list result")?;
    Ok(listed
        .terminals
        .iter()
        .filter(|terminal| terminal.state == "live" && !terminal.address.contains('/'))
        .map(Terminal::to_pane)
        .collect())
}

/// Start `cmd` in a new terminal and return its address, adding the berth
/// variables from `env` to the program's environment.
pub fn spawn(
    name: &str,
    cwd: &std::path::Path,
    cmd: &[String],
    env: &[(String, String)],
) -> Result<String> {
    #[cfg(unix)]
    {
        spawn_in_terminal(name, cwd, cmd, env)
    }
    #[cfg(windows)]
    {
        spawn_over_rpc(name, cwd, cmd, env)
    }
}

/// Start `cmd` in a new terminal and return its address. `env` rides on an
/// `env` wrapper — the CLI has no --env flag and the core's environment is
/// not the caller's — which execs the program, keeping agent detection on
/// the foreground process. A taken name gains a numeric suffix.
#[cfg(unix)]
fn spawn_in_terminal(
    name: &str,
    cwd: &std::path::Path,
    cmd: &[String],
    env: &[(String, String)],
) -> Result<String> {
    let base = terminal_name(name);
    let mut argv: Vec<String> = vec!["env".into()];
    argv.extend(
        crate::host::berth_env()
            .iter()
            .map(|(k, v)| format!("{k}={v}")),
    );
    argv.extend(env.iter().map(|(k, v)| format!("{k}={v}")));
    argv.extend(cmd.iter().cloned());
    for attempt in 0..100 {
        let name = if attempt == 0 {
            base.clone()
        } else {
            format!("{base}-{attempt}")
        };
        let output = command()
            .args([
                "run",
                "--bg",
                "--json",
                "--no-parent",
                "--no-notify",
                "--cwd",
            ])
            .arg(cwd)
            .args(["--name", &name, "--"])
            .args(&argv)
            .output()
            .context("herdr-core run")?;
        let text = String::from_utf8_lossy(&output.stdout);
        if output.status.success() {
            let value: serde_json::Value =
                serde_json::from_str(&text).context("herdr-core run result")?;
            return value["address"]
                .as_str()
                .map(str::to_string)
                .context("herdr-core run reported no terminal address");
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let error: serde_json::Value = serde_json::from_str(&stderr).unwrap_or_default();
        if error["error"]["kind"] == "name_taken" {
            continue;
        }
        bail!("herdr-core run failed: {}", stderr.trim());
    }
    bail!("herdr-core has no free terminal name like {base:?}")
}

/// Start `cmd` in a new terminal and return its address. Windows has no
/// `env` to wrap the program with, so the API's `env` overrides carry the
/// berth variables and the program stays the terminal's first process. A
/// taken name gains a numeric suffix.
#[cfg(windows)]
fn spawn_over_rpc(
    name: &str,
    cwd: &std::path::Path,
    cmd: &[String],
    env: &[(String, String)],
) -> Result<String> {
    let base = terminal_name(name);
    let mut vars: std::collections::BTreeMap<String, String> =
        crate::host::berth_env().into_iter().collect();
    vars.extend(env.iter().cloned());
    for attempt in 0..100 {
        let name = if attempt == 0 {
            base.clone()
        } else {
            format!("{base}-{attempt}")
        };
        match rpc("terminal.run", run_params(&name, cwd, cmd, &vars)) {
            Ok(value) => {
                return value["address"]
                    .as_str()
                    .map(str::to_string)
                    .context("herdr-core run reported no terminal address");
            }
            Err(error) if rpc_kind(&error) == Some("name_taken") => continue,
            Err(error) => return Err(error.context("herdr-core run")),
        }
    }
    bail!("herdr-core has no free terminal name like {base:?}")
}

#[cfg(windows)]
fn run_params(
    name: &str,
    cwd: &std::path::Path,
    cmd: &[String],
    vars: &std::collections::BTreeMap<String, String>,
) -> serde_json::Value {
    serde_json::json!({
        "argv": cmd,
        "cwd": plain_path(cwd),
        "env": vars,
        "name": name,
        "no_parent": true,
        "no_notify": true,
    })
}

/// A path as the core's programs read it: verbatim prefixes (`\\?\C:\...`,
/// `\\?\UNC\host\share`) are dropped, since cmd and `.cmd` shims reject them.
#[cfg(windows)]
fn plain_path(path: &std::path::Path) -> String {
    let text = path.display().to_string();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        text
    }
}

/// hc names are 1-32 of a-z 0-9 - _; leave room for a collision suffix.
fn terminal_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(28)
        .collect();
    if clean.is_empty() {
        "agent".into()
    } else {
        clean
    }
}

/// Attach when a person is watching; scripts only start the terminal.
pub fn attach_if_interactive(address: &str) -> Result<()> {
    if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        attach(address)?;
    }
    Ok(())
}

pub fn attach(address: &str) -> Result<()> {
    let status = command()
        .args(["attach", address])
        .status()
        .context("herdr-core attach")?;
    if !status.success() {
        bail!("herdr-core attach failed for {address}");
    }
    Ok(())
}

pub fn kill(address: &str) -> Result<()> {
    let output = command()
        .args(["kill", address])
        .output()
        .context("herdr-core kill")?;
    if !output.status.success() {
        bail!(
            "herdr-core kill failed for {address}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Visible screen content. `hc read` prints text even when piped.
pub fn read_screen(address: &str) -> Result<String> {
    read(address, &[])
}

/// Screen plus scrollback, for a best-effort transcript.
pub fn read_transcript(address: &str) -> Result<String> {
    read(address, &["--lines", TRANSCRIPT_LINES])
}

fn read(address: &str, args: &[&str]) -> Result<String> {
    let output = command()
        .arg("read")
        .args(args)
        .arg(address)
        .output()
        .context("herdr-core read")?;
    if !output.status.success() {
        bail!(
            "herdr-core read failed for {address}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Paste `message` into the terminal and submit it. hc presses Enter itself
/// and refuses a blocked program unless forced, which agent-berth never is.
pub fn send_message(address: &str, message: &str) -> Result<()> {
    if let Some(ch) = message
        .chars()
        .find(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
    {
        bail!("message contains control character {ch:?}; it would be typed as a key");
    }
    let mut child = command()
        .args(["send", address, "--", message])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("herdr-core send")?;
    let deadline = Instant::now() + SEND_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().context("herdr-core send")? {
            if !status.success() {
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = pipe.read_to_string(&mut stderr);
                }
                bail!("herdr-core send failed for {address}: {}", stderr.trim());
            }
            return Ok(());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "herdr-core send to {address} timed out waiting for the terminal's draft to clear"
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// A JSON-RPC error from the core, kept parsed so callers can read its kind.
#[derive(Debug)]
struct RpcFailure {
    method: String,
    error: serde_json::Value,
}

impl std::fmt::Display for RpcFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "herdr-core {} failed: {}", self.method, self.error)
    }
}

impl std::error::Error for RpcFailure {}

fn response_value(method: &str, line: &[u8]) -> Result<serde_json::Value> {
    let response: serde_json::Value =
        serde_json::from_slice(line).context("herdr-core response")?;
    if let Some(error) = response.get("error") {
        return Err(RpcFailure {
            method: method.to_string(),
            error: error.clone(),
        }
        .into());
    }
    Ok(response["result"].clone())
}

#[cfg(windows)]
fn rpc_kind(error: &anyhow::Error) -> Option<&str> {
    let failure = error.downcast_ref::<RpcFailure>()?;
    failure
        .error
        .pointer("/data/kind")
        .and_then(serde_json::Value::as_str)
}

/// One API call straight to the core's socket: connect, write the request,
/// read the first response line. Connecting directly never starts a core —
/// `hc connect` would start one when nobody is listening, even through a
/// stale socket file — and a timed-out call leaves no process behind. The
/// full terminal facts (pid, foreground, labels) arrive in one call, where
/// the CLI's `ls` summary would need a `get` each.
#[cfg(unix)]
fn rpc(method: &str, params: serde_json::Value) -> Result<serde_json::Value> {
    use std::os::unix::net::UnixStream;

    let socket = socket().context("no herdr-core socket path")?;
    let mut stream = UnixStream::connect(&socket)
        .with_context(|| format!("herdr-core is not listening at {}", socket.display()))?;
    stream
        .set_read_timeout(Some(RPC_TIMEOUT))
        .context("herdr-core socket read timeout")?;
    stream
        .set_write_timeout(Some(RPC_TIMEOUT))
        .context("herdr-core socket write timeout")?;
    let request =
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    stream
        .write_all(format!("{request}\n").as_bytes())
        .context("herdr-core request")?;
    let mut line = String::new();
    BufReader::new(&mut stream)
        .read_line(&mut line)
        .context("herdr-core response")?;
    response_value(method, line.trim_end().as_bytes())
}

/// One API call straight to the core's pipe, with the same shape as the
/// unix socket call: connect, write the request, read the first response
/// line. Peeking bounds the read by `RPC_TIMEOUT` without a helper thread,
/// and a busy pipe is retried, as hc's own client does.
#[cfg(windows)]
fn rpc(method: &str, params: serde_json::Value) -> Result<serde_json::Value> {
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle, RawHandle};
    use windows_sys::Win32::Foundation::{
        ERROR_PIPE_BUSY, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
    use windows_sys::Win32::System::Pipes::{PeekNamedPipe, WaitNamedPipeW};

    let pipe = socket_name().context("no herdr-core pipe name")?;
    let path = widestring::U16CString::from_str(format!(r"\\.\pipe\{pipe}"))
        .context("herdr-core pipe name")?;
    let deadline = Instant::now() + RPC_TIMEOUT;
    let handle = loop {
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            break handle;
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && Instant::now() < deadline {
            unsafe { WaitNamedPipeW(path.as_ptr(), 100) };
            continue;
        }
        return Err(error)
            .with_context(|| format!("herdr-core is not listening at \\\\.\\pipe\\{pipe}"));
    };
    let mut stream =
        std::fs::File::from(unsafe { OwnedHandle::from_raw_handle(handle as RawHandle) });
    let request =
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let mut payload = serde_json::to_vec(&request).context("encode herdr-core request")?;
    payload.push(b'\n');
    stream.write_all(&payload).context("herdr-core request")?;
    let handle: HANDLE = stream.as_raw_handle().cast();
    let mut response: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let mut available = 0u32;
        let peeked = unsafe {
            PeekNamedPipe(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        };
        if peeked == 0 {
            return Err(std::io::Error::last_os_error()).context("herdr-core response");
        }
        if available == 0 {
            if Instant::now() >= deadline {
                bail!(
                    "herdr-core did not answer within {}s",
                    RPC_TIMEOUT.as_secs()
                );
            }
            thread::sleep(Duration::from_millis(10));
            continue;
        }
        let want = (available as usize).min(chunk.len());
        let read = stream
            .read(&mut chunk[..want])
            .context("herdr-core response")?;
        if read == 0 {
            bail!("herdr-core closed the pipe");
        }
        response.extend_from_slice(&chunk[..read]);
        if let Some(end) = response.iter().position(|byte| *byte == b'\n') {
            response.truncate(end);
            return response_value(method, &response);
        }
    }
}

fn command() -> Command {
    Command::new(cli().map_or_else(|| PathBuf::from(CLI_NAMES[0]), |(_, path)| path))
}

#[cfg(test)]
#[path = "herdr_tests.rs"]
mod tests;
