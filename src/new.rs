use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};

use crate::db;
use crate::duration::format_duration;
use crate::herdr;
use crate::host::{self, Host};
use crate::ipc::{self, WatchClient, WatchEvent};
use crate::paths::{Context as AppContext, DELEGATOR_ENV};
use crate::resume;
use crate::self_cmd;
use crate::tmux::{self, Pane};

const POLL: Duration = Duration::from_millis(500);
const PANE_CHECK: Duration = Duration::from_millis(500);

/// Whose stable id the new agent gets as its delegator, to `reply` to.
pub enum Delegator {
    /// The agent running `new`, when it is a tracked session.
    Caller,
    Named(String),
    Unset,
}

impl Delegator {
    fn resolve(self, ctx: &AppContext) -> Option<String> {
        match self {
            Self::Caller => self_cmd::identity(ctx).map(|this| this.id()),
            Self::Named(id) => Some(id),
            Self::Unset => None,
        }
    }
}

/// Start `cmd` in a new terminal of the selected host — a window of the
/// current directory's tmux session, the same session `resume` uses, or a
/// herdr terminal — and print the new pane's id. With `wait`, print the
/// stable id of the session the pane reports instead.
///
/// Returns the process exit code: 4 when the wait times out.
pub fn run(
    ctx: &AppContext,
    cmd: &[String],
    wait: Option<Duration>,
    delegator: Delegator,
) -> Result<i32> {
    let Some(program) = cmd.first() else {
        bail!("provide the agent command to run");
    };
    let cwd = std::env::current_dir().context("read the current directory")?;
    let window = window_name(program);
    let env: Vec<(String, String)> = delegator
        .resolve(ctx)
        .into_iter()
        .map(|id| (DELEGATOR_ENV.to_string(), id))
        .collect();
    match host::for_spawn()? {
        Host::Tmux => start_tmux(ctx, cmd, wait, &cwd, &window, &env),
        Host::Herdr => start_herdr(ctx, cmd, wait, &cwd, &window, &env),
    }
}

fn start_tmux(
    ctx: &AppContext,
    cmd: &[String],
    wait: Option<Duration>,
    cwd: &Path,
    window: &str,
    env: &[(String, String)],
) -> Result<i32> {
    if !tmux::available() {
        bail!("tmux is required to start an agent");
    }
    let session = tmux::ensure_session(cwd)?;
    let pane_id = tmux::spawn_window(&session, window, cwd, cmd, env)?;
    // Only the pane or session id goes to stdout, so scripts can capture it.
    eprintln!(
        "started {} in tmux {session} window {window} (pane {pane_id})",
        cmd.join(" ")
    );
    let Some(timeout) = wait else {
        println!("{pane_id}");
        resume::attach_if_interactive(&session)?;
        return Ok(0);
    };
    let Some(id) = await_report(ctx, &pane_id, timeout, || tmux::list_panes(true))? else {
        return Ok(timeout_exit(&pane_id, timeout));
    };
    println!("{id}");
    resume::attach_if_interactive(&session)?;
    Ok(0)
}

fn start_herdr(
    ctx: &AppContext,
    cmd: &[String],
    wait: Option<Duration>,
    cwd: &Path,
    window: &str,
    env: &[(String, String)],
) -> Result<i32> {
    if !herdr::available() {
        bail!("herdr-core is required to start an agent");
    }
    let address = herdr::spawn(window, cwd, cmd, env)?;
    eprintln!("started {} in herdr terminal {address}", cmd.join(" "));
    let Some(timeout) = wait else {
        println!("{address}");
        herdr::attach_if_interactive(&address)?;
        return Ok(0);
    };
    let Some(id) = await_report(ctx, &address, timeout, herdr::list_panes)? else {
        return Ok(timeout_exit(&address, timeout));
    };
    println!("{id}");
    herdr::attach_if_interactive(&address)?;
    Ok(0)
}

fn timeout_exit(pane_id: &str, timeout: Duration) -> i32 {
    eprintln!(
        "the agent in {pane_id} has not reported within {}; it may still be starting, or run `agent-berth doctor`",
        format_duration(timeout)
    );
    4
}

/// Stable id of the session the pane shows once its first report arrives, or
/// `None` when `timeout` passes first. The pane closing before any report
/// means the command failed to start.
fn await_report(
    ctx: &AppContext,
    pane_id: &str,
    timeout: Duration,
    list: impl Fn() -> Result<Vec<Pane>>,
) -> Result<Option<String>> {
    let deadline = Instant::now() + timeout;
    let mut client = WatchClient::connect(ctx, ipc::DEFAULT_TIMEOUT).ok();
    loop {
        let panes = list()?;
        if !panes.iter().any(|pane| pane.id == pane_id) {
            bail!("the agent in {pane_id} exited before reporting; run `agent-berth doctor`");
        }
        let (sessions, mut seq) = fetch_stored(ctx, &mut client)?;
        if let Some(this) = self_cmd::in_pane(&sessions, &panes, pane_id).first() {
            return Ok(Some(this.id()));
        }
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let remaining = deadline - now;
            if let (Some(watch), Some(cur_seq)) = (client.as_mut(), seq) {
                match watch.watch(Some(cur_seq), remaining.min(PANE_CHECK)) {
                    Ok(WatchEvent::Changed(_)) => break,
                    Ok(WatchEvent::Timeout(next_seq)) => {
                        seq = Some(next_seq);
                        let panes = list()?;
                        if !panes.iter().any(|pane| pane.id == pane_id) {
                            bail!(
                                "the agent in {pane_id} exited before reporting; run `agent-berth doctor`"
                            );
                        }
                        if Instant::now() >= deadline {
                            return Ok(None);
                        }
                    }
                    Err(_) => {
                        client = None;
                        break;
                    }
                }
            } else {
                std::thread::sleep(POLL.min(remaining));
                break;
            }
        }
    }
}

fn fetch_stored(
    ctx: &AppContext,
    client: &mut Option<WatchClient>,
) -> Result<(Vec<crate::store::ListedSession>, Option<u64>)> {
    if client.is_none() {
        *client = WatchClient::connect(ctx, ipc::DEFAULT_TIMEOUT).ok();
    }
    if let Some(conn) = client.as_mut() {
        match conn.list_stored() {
            Ok(res) => return Ok(res),
            Err(_) => {
                *client = None;
            }
        }
    }
    Ok((db::query_stored(ctx)?, None))
}

fn window_name(program: &str) -> String {
    let name = Path::new(program)
        .file_stem()
        .map_or_else(|| program.into(), |stem| stem.to_string_lossy());
    name.chars().take(24).collect()
}

#[cfg(test)]
#[path = "new_tests.rs"]
mod tests;
