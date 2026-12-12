//! The terminal hosts that run agent sessions: tmux and herdr-core.
use anyhow::{Result, bail};
use serde::Serialize;

use crate::herdr;
use crate::tmux::{self, Pane};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Host {
    #[default]
    Tmux,
    Herdr,
}

impl Host {
    /// The host a pane id belongs to: tmux ids are `%N`, herdr addresses
    /// `tN`, names, or `machine/tN`.
    pub fn of_id(id: &str) -> Self {
        if id.starts_with('%') {
            Self::Tmux
        } else {
            Self::Herdr
        }
    }

    pub fn noun(self) -> &'static str {
        match self {
            Self::Tmux => "tmux pane",
            Self::Herdr => "herdr terminal",
        }
    }
}

/// The host new sessions start in: `AGENT_BERTH_HOST` wins; otherwise the
/// enclosing host, tmux before herdr so tmux inside an hc terminal keeps
/// its panes; otherwise tmux.
pub fn for_spawn() -> Result<Host> {
    choose(
        std::env::var("AGENT_BERTH_HOST")
            .ok()
            .filter(|value| !value.is_empty())
            .as_deref(),
        tmux_inside(),
        herdr::inside(),
    )
}

fn choose(requested: Option<&str>, tmux_inside: bool, herdr_inside: bool) -> Result<Host> {
    match requested {
        Some("tmux") => Ok(Host::Tmux),
        Some("herdr") => Ok(Host::Herdr),
        Some(other) => bail!("AGENT_BERTH_HOST must be tmux or herdr, not {other:?}"),
        None if herdr_inside && !tmux_inside => Ok(Host::Herdr),
        None => Ok(Host::Tmux),
    }
}

fn tmux_inside() -> bool {
    ["TMUX", "TMUX_PANE"]
        .iter()
        .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
}

/// `AGENT_BERTH_*` overrides to forward into a new terminal: the host's
/// server passes its own startup environment to the processes it spawns,
/// not the caller's. The caller's own delegator is not an override to
/// forward; `new` names the new session's delegator explicitly.
pub fn berth_env() -> Vec<(String, String)> {
    let mut vars: Vec<(String, String)> = std::env::vars()
        .filter(|(key, _)| key.starts_with("AGENT_BERTH_") && key != crate::paths::DELEGATOR_ENV)
        .collect();
    vars.sort();
    vars
}

/// Panes of every host that is installed and running, tmux first. A host
/// that fails to list contributes no panes rather than failing the caller.
pub fn list_panes() -> Vec<Pane> {
    let mut panes = if tmux::available() {
        tmux::list_panes(true).unwrap_or_default()
    } else {
        Vec::new()
    };
    if herdr::available() {
        panes.extend(herdr::list_panes().unwrap_or_default());
    }
    panes
}

pub fn attach(pane: &Pane) -> Result<()> {
    match pane.host {
        Host::Tmux => tmux::attach_pane(pane),
        Host::Herdr => herdr::attach(&pane.id),
    }
}

pub fn kill(pane: &Pane) -> Result<()> {
    match pane.host {
        Host::Tmux => tmux::kill_pane(&pane.id),
        Host::Herdr => herdr::kill(&pane.id),
    }
}

/// Visible content of the pane with this id, on whichever host owns it.
pub fn capture(id: &str) -> Result<String> {
    match Host::of_id(id) {
        Host::Tmux => tmux::capture_pane(id),
        Host::Herdr => herdr::read_screen(id),
    }
}

/// fzf preview command for `{1}`, the pane id, dispatching on the id's host.
pub fn preview_command() -> String {
    let tmux = tmux::preview_command();
    #[cfg(windows)]
    {
        let herdr = format!(
            "{} read {{1}} | Select-Object -Last $lines",
            herdr::cli_name()
        );
        format!(
            "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
             $lines = if ($env:FZF_PREVIEW_LINES) {{ [int]$env:FZF_PREVIEW_LINES }} else {{ 40 }}; \
             if ('{{1}}' -like '%*') {{ {tmux} }} else {{ {herdr} }}"
        )
    }
    #[cfg(not(windows))]
    {
        let herdr = format!(
            "{} read {{1}} | tail -n \"${{FZF_PREVIEW_LINES:-40}}\"",
            herdr::cli_name()
        );
        format!("case {{1}} in %*) {tmux};; *) {herdr};; esac")
    }
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;
