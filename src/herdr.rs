//! herdr-core (`hc`) terminals: a tmux-like host reached through its CLI and
//! its stdin/stdout API (`hc connect`).
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use crate::host::Host;
use crate::tmux::Pane;

const BIN: &str = "herdr-core";
const RPC_TIMEOUT: Duration = Duration::from_secs(5);
/// `hc send` waits out a human's unfinished draft (`draft_wait`, default
/// 60s) before typing; cap the wait so a stuck draft cannot hang a caller.
const SEND_TIMEOUT: Duration = Duration::from_secs(75);
const TRANSCRIPT_LINES: &str = "10000";

pub fn available() -> bool {
    // hc ships for Windows too, but the spawn env wrapper and the socket
    // detection here are unix-only; keep Windows on tmux/psmux for now.
    !cfg!(windows) && crate::paths::on_path(BIN)
}

/// Whether this process runs inside an hc terminal.
pub fn inside() -> bool {
    std::env::var_os("HC_TERMINAL_ID").is_some_and(|value| !value.is_empty())
}

fn socket() -> Option<PathBuf> {
    if let Some(path) = crate::paths::env_path("HC_SOCKET") {
        return Some(path);
    }
    Some(
        crate::paths::env_path("XDG_RUNTIME_DIR")?
            .join("herdr-core")
            .join("default.sock"),
    )
}

/// Whether the core is listening. Listing must not start it: agent-berth
/// polls in a loop, and a merely installed hc should stay dormant.
pub fn running() -> bool {
    socket().is_some_and(|path| path.exists())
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

/// Start `cmd` in a new terminal and return its address. `env` rides on an
/// `env` wrapper — the CLI has no --env flag and the core's environment is
/// not the caller's — which execs the program, keeping agent detection on
/// the foreground process. A taken name gains a numeric suffix.
pub fn spawn(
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

/// One API call over `hc connect`: write the request, close stdin, read the
/// first response line. The full terminal facts (pid, foreground, labels)
/// arrive in one call, where the CLI's `ls` summary would need a `get` each.
fn rpc(method: &str, params: serde_json::Value) -> Result<serde_json::Value> {
    let mut child = command()
        .arg("connect")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("herdr-core is not available")?;
    let request =
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    child
        .stdin
        .take()
        .context("herdr-core connect stdin")?
        .write_all(format!("{request}\n").as_bytes())
        .context("herdr-core connect request")?;
    let stdout = child.stdout.take().context("herdr-core connect stdout")?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).read_line(&mut line);
        let _ = tx.send(line);
    });
    let line = rx
        .recv_timeout(RPC_TIMEOUT)
        .context("herdr-core connect timed out")?;
    let _ = child.kill();
    let _ = child.wait();
    let response: serde_json::Value =
        serde_json::from_str(&line).context("herdr-core connect response")?;
    if let Some(error) = response.get("error") {
        bail!("herdr-core {method} failed: {error}");
    }
    Ok(response["result"].clone())
}

fn command() -> Command {
    Command::new(BIN)
}

#[cfg(test)]
#[path = "herdr_tests.rs"]
mod tests;
