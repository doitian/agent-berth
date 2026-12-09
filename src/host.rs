//! The terminal hosts that run agent sessions: tmux and herdr-core.
use anyhow::Result;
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

/// Panes of every host that is installed and running, tmux first. A host
/// that fails to list contributes no panes rather than failing the caller.
pub fn list_panes() -> Vec<Pane> {
    let mut panes = if tmux::available() {
        tmux::list_panes(true).unwrap_or_default()
    } else {
        Vec::new()
    };
    if herdr::available() && herdr::running() {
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
        tmux
    }
    #[cfg(not(windows))]
    {
        let herdr = "herdr-core read {1} | tail -n \"${FZF_PREVIEW_LINES:-40}\"";
        format!("case {{1}} in %*) {tmux};; *) {herdr};; esac")
    }
}
