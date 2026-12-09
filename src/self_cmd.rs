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
        Some(this) => Ok(this),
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
/// tool, such as Pi's `PI_SESSION_ID`.
fn from_env(get: impl Fn(&str) -> Option<String>) -> Option<Identity> {
    providers::all().iter().find_map(|provider| {
        let session_id = get(provider.session_env()?).filter(|id| !id.is_empty())?;
        Some(Identity {
            provider: provider.name().to_string(),
            session_id,
        })
    })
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
    let chain = process::ancestors(std::process::id());
    let pane_id = chain
        .iter()
        .find_map(|pid| panes.iter().find(|pane| pane.pid == *pid))
        .map(|pane| pane.id.clone())
        .unwrap_or_else(|| {
            // No pane roots an ancestor: the environment's pane id, with a
            // stale inherited TMUX_PANE giving way to the hc terminal.
            if in_pane(&sessions, &panes, env_pane.trim()).is_empty()
                && tmux_pane.is_some()
                && let Some(hc) = hc_terminal
            {
                hc
            } else {
                env_pane.clone()
            }
        });
    let noun = Host::of_id(pane_id.trim()).noun();
    let mut showing = in_pane(&sessions, &panes, pane_id.trim());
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
    let me = std::process::id();
    let mut showing: Vec<&ListedSession> = sessions
        .iter()
        .filter(|session| showing_pane(session, panes, me).is_some_and(|pane| pane.id == pane_id))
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
