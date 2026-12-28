//! The calling agent's own identity: its stable session id, derived from the
//! provider's shell-tool environment when it exposes one, or from the
//! enclosing terminal pane otherwise.
use anyhow::{Context as _, Result, bail};

use crate::host::{self, Host};
use crate::hubs::tmux::showing_pane;
use crate::paths::Context;
use crate::store::{ListedSession, display_id};
use crate::tmux::Pane;
use crate::{db, list, process, providers};

pub(crate) struct Identity {
    pub provider: String,
    pub session_id: String,
}

impl Identity {
    pub fn id(&self) -> String {
        display_id(&self.provider, &self.session_id)
    }
}

pub fn run(ctx: &Context, json: bool) -> Result<()> {
    let this = resolve(ctx)?;
    if !json {
        println!("{}", this.id());
        return Ok(());
    }
    let sessions = db::query_stored(ctx)?;
    let session = sessions
        .iter()
        .find(|session| session.provider == this.provider && session.session_id == this.session_id)
        .with_context(|| {
            format!(
                "{} session {} has not reported to agent-berth yet",
                this.provider, this.session_id
            )
        })?;
    let panes = host::list_panes();
    println!("{}", list::to_json_object(session, &panes)?);
    Ok(())
}

/// The agent running this command, or why none can be named.
fn resolve(ctx: &Context) -> Result<Identity> {
    match from_env(env_value) {
        Some(mut this) => {
            if this.provider == "pi"
                && pi_provider_from_env(env_value).is_none()
                && let Ok(sessions) = db::query_stored(ctx)
            {
                this.provider = disambiguate_pi_stored(&sessions, &this.session_id).to_string();
            }
            Ok(this)
        }
        None => from_current_pane(ctx),
    }
}

/// The agent running this command, for callers that also work without one,
/// such as a human in a shell pane.
pub(crate) fn identity(ctx: &Context) -> Option<Identity> {
    resolve(ctx).ok()
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// Provider and native session id when the agent exposes them to its shell
/// tool, such as Pi's and Oh My Pi's `PI_SESSION_ID`.
fn from_env(get: impl Fn(&str) -> Option<String>) -> Option<Identity> {
    providers::all().iter().find_map(|provider| {
        let var = provider.session_env()?;
        let session_id = get(var).filter(|id| !id.is_empty())?;
        let name = if var == "PI_SESSION_ID" {
            pi_provider_from_env(&get).unwrap_or("pi")
        } else {
            provider.name()
        };
        Some(Identity {
            provider: name.to_string(),
            session_id,
        })
    })
}

/// Distinguishes `omp` from `pi` via `PI_SESSION_FILE`, which `omp` sets to the
/// session JSONL path alongside `PI_SESSION_ID`.
fn pi_provider_from_env(get: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
    let file = get("PI_SESSION_FILE").filter(|value| !value.is_empty())?;
    let omp_match = get("OMP_CODING_AGENT_DIR")
        .filter(|dir| !dir.is_empty())
        .and_then(|dir| path_prefix_len(&file, &dir));
    let pi_match = get("PI_CODING_AGENT_DIR")
        .filter(|dir| !dir.is_empty())
        .and_then(|dir| path_prefix_len(&file, &dir));
    match (omp_match, pi_match) {
        (Some(omp_len), Some(pi_len)) => {
            return Some(if omp_len >= pi_len { "omp" } else { "pi" });
        }
        (Some(_), None) => return Some("omp"),
        (None, Some(_)) => return Some("pi"),
        (None, None) => {}
    }
    let parts = path_components(&file);
    let dirs = &parts[..parts.len().saturating_sub(1)];
    for part in dirs.iter().rev() {
        if part.eq_ignore_ascii_case(".omp") {
            return Some("omp");
        }
        if part.eq_ignore_ascii_case(".pi") {
            return Some("pi");
        }
    }
    for part in dirs.iter().rev() {
        if part.eq_ignore_ascii_case("omp") {
            return Some("omp");
        }
        if part.eq_ignore_ascii_case("pi") {
            return Some("pi");
        }
    }
    None
}

fn path_components(path: &str) -> Vec<&str> {
    path.split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .collect()
}

fn path_prefix_len(path: &str, dir: &str) -> Option<usize> {
    let path_parts = path_components(path);
    let dir_parts = path_components(dir);
    if dir_parts.is_empty() || path_parts.len() < dir_parts.len() {
        return None;
    }
    let matches = path_parts.iter().zip(&dir_parts).all(|(a, b)| {
        if cfg!(windows) {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    });
    matches.then_some(dir_parts.len())
}

fn disambiguate_pi_stored(sessions: &[ListedSession], session_id: &str) -> &'static str {
    let has_omp = sessions
        .iter()
        .any(|s| s.provider == "omp" && s.session_id == session_id);
    let has_pi = sessions
        .iter()
        .any(|s| s.provider == "pi" && s.session_id == session_id);
    if has_omp && !has_pi { "omp" } else { "pi" }
}

/// Identity of the session the current terminal pane shows right now. The
/// enclosing terminal is found by process ancestry, innermost first: an
/// inherited TMUX_PANE or HC_TERMINAL_ID can name an outer host's pane.
fn from_current_pane(ctx: &Context) -> Result<Identity> {
    let tmux_pane = env_value("TMUX_PANE");
    let hc_terminal = env_value("HC_TERMINAL_ID");
    let env_pane = tmux_pane
        .as_deref()
        .or(hc_terminal.as_deref())
        .context(
            "not inside a known agent session: no provider session id in the environment and neither $TMUX_PANE nor $HC_TERMINAL_ID is set",
        )?
        .to_string();
    let sessions = db::query_stored(ctx)?;
    let panes = host::list_panes();
    let processes = process::Table::default();
    let chain = processes.ancestors(std::process::id());
    let pane_id = chain
        .iter()
        .find_map(|pid| panes.iter().find(|pane| pane.pid == *pid))
        .map(|pane| pane.id.clone())
        .unwrap_or_else(|| {
            // No pane roots an ancestor: the environment's pane id, with a
            // stale inherited TMUX_PANE giving way to the hc terminal.
            if in_pane_with_processes(&sessions, &panes, env_pane.trim(), &processes).is_empty()
                && tmux_pane.is_some()
                && let Some(hc) = hc_terminal
            {
                hc
            } else {
                env_pane.clone()
            }
        });
    let noun = Host::of_id(pane_id.trim()).noun();
    let mut showing = in_pane_with_processes(&sessions, &panes, pane_id.trim(), &processes);
    match showing.len() {
        0 => bail!("no agent session is running in {noun} {pane_id}"),
        1 => Ok(showing.remove(0)),
        _ => bail!(
            "{noun} {pane_id} shows several sessions; pick one with `agent-berth search --tmux-pane {pane_id}`"
        ),
    }
}

/// Sessions the pane shows now, newest first, as provider/id pairs.
pub(crate) fn in_pane(sessions: &[ListedSession], panes: &[Pane], pane_id: &str) -> Vec<Identity> {
    in_pane_with_processes(sessions, panes, pane_id, &process::Table::default())
}

fn in_pane_with_processes(
    sessions: &[ListedSession],
    panes: &[Pane],
    pane_id: &str,
    processes: &process::Table,
) -> Vec<Identity> {
    let me = std::process::id();
    let mut showing: Vec<&ListedSession> = sessions
        .iter()
        .filter(|session| {
            showing_pane(session, panes, me, processes).is_some_and(|pane| pane.id == pane_id)
        })
        .collect();
    showing.sort_by_key(|a| std::cmp::Reverse(a.created_ms));
    showing
        .into_iter()
        .map(|session| Identity {
            provider: session.provider.clone(),
            session_id: session.session_id.clone(),
        })
        .collect()
}

#[cfg(test)]
#[path = "self_cmd_tests.rs"]
mod tests;
