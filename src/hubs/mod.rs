//! Hosts that run agent sessions and can reach them without the agent's help.
//! A hub supplies the default behaviour of each session feature; a provider
//! decides whether to delegate to it or use its own native support.
use std::fmt::Debug;
use std::sync::OnceLock;

use anyhow::{Result, anyhow};

use crate::host::Host;
use crate::paths::Context as AppContext;
use crate::process;
use crate::status::Source;
use crate::store::ListedSession;
use crate::tmux::Pane;
use crate::transcript::{self, Conversation};

pub(crate) mod herdr;
pub(crate) mod tmux;

pub use herdr::Herdr;
pub use tmux::Tmux;

pub trait Hub: Debug + Send + Sync {
    /// The hub runs this session, so it can act on it.
    fn hosts(&self, session: &ListedSession) -> bool;

    fn focus(&self, ctx: &AppContext, session: &ListedSession) -> Result<()>;

    /// Focusing drives this terminal's tmux client, so a full-screen caller
    /// must run it on its own thread and may need to release the terminal.
    fn focus_in_foreground(&self, _session: &ListedSession) -> bool {
        false
    }

    /// Focusing only switches an already attached client, leaving this
    /// terminal free; a full-screen caller need not release it then.
    fn focus_keeps_terminal(&self) -> bool {
        false
    }

    fn send(&self, session: &ListedSession, message: &str) -> Result<()>;

    /// The whole conversation, as the hub can read it.
    fn transcript(&self, session: &ListedSession) -> Result<Conversation>;

    /// Live view of the conversation, or `None` when the hub cannot show it.
    fn preview(&self, ctx: &AppContext, session: &ListedSession) -> Option<Preview>;
}

#[derive(Debug, Clone, PartialEq)]
pub enum Preview {
    /// The pane shows the session's own output.
    Pane(Pane),
    /// The session's conversation, read from its transcript log.
    Log(transcript::Source),
}

/// Hub hosting `session`: the tmux pane or herdr terminal it runs in, tried
/// in that order, falling back to tmux for its error messages.
///
/// Only CLI sessions run in a terminal, so a desktop session's hub never
/// hosts it and its provider focuses it in the desktop app instead.
pub fn resolve(session: &ListedSession, tmux: impl FnOnce() -> Tmux) -> Box<dyn Hub> {
    if session.source != Source::Cli {
        return Box::new(Tmux::new(None, false));
    }
    let tmux = tmux();
    // A session with no live process runs in no terminal; leave it to the
    // hub's own liveness error without listing any host's panes.
    if alive(session) && !tmux.hosts(session) && crate::herdr::available() {
        let herdr = Herdr::lookup();
        if herdr.hosts(session) {
            return Box::new(herdr);
        }
    }
    Box::new(tmux)
}

/// Like [`resolve`], for a caller that already resolved the session's pane
/// among every host's panes, so it runs no host commands.
pub fn located(session: &ListedSession, pane: Option<Pane>, own_content: bool) -> Box<dyn Hub> {
    if session.source != Source::Cli {
        return Box::new(Tmux::new(None, false));
    }
    match pane {
        Some(pane) if pane.host == Host::Herdr => {
            if alive(session) {
                Box::new(Herdr::new(Some(pane), own_content))
            } else {
                Box::new(Tmux::new(None, false))
            }
        }
        pane => Box::new(Tmux::new(pane, own_content)),
    }
}

fn alive(session: &ListedSession) -> bool {
    session.pid.is_some_and(process::pid_alive) || session.pane_pid.is_some_and(process::pid_alive)
}

#[derive(Debug)]
enum Panes {
    /// The caller already resolved the session's pane.
    Resolved(Option<Located>),
    /// Listed on first use, so a hub that is never asked for a pane runs no
    /// host commands. Errors are kept as text to report on every use.
    Lazy {
        panes: OnceLock<Result<Vec<Pane>, String>>,
        processes: process::Table,
    },
}

#[derive(Debug, Clone)]
struct Located {
    pane: Pane,
    /// The pane shows this session's own output rather than hosting it as a
    /// background tab.
    own_content: bool,
}

impl Panes {
    fn resolved(pane: Option<Pane>, own_content: bool) -> Self {
        Self::Resolved(pane.map(|pane| Located { pane, own_content }))
    }

    fn lazy() -> Self {
        Self::Lazy {
            panes: OnceLock::new(),
            processes: process::Table::default(),
        }
    }

    #[cfg(test)]
    fn listed(panes: Vec<Pane>) -> Self {
        Self::Lazy {
            panes: OnceLock::from(Ok(panes)),
            processes: process::Table::default(),
        }
    }

    fn locate(
        &self,
        session: &ListedSession,
        list: impl FnOnce() -> Result<Vec<Pane>>,
    ) -> Result<Option<Located>> {
        let (panes, processes) = match self {
            Self::Resolved(located) => return Ok(located.clone()),
            Self::Lazy { panes, processes } => (
                panes.get_or_init(|| list().map_err(|error| format!("{error:#}"))),
                processes,
            ),
        };
        let panes = panes.as_ref().map_err(|error| anyhow!("{error}"))?;
        Ok(
            tmux::resolve_session_pane(panes, session, std::process::id(), processes).map(
                |resolved| Located {
                    pane: resolved.pane.clone(),
                    own_content: resolved.own_content,
                },
            ),
        )
    }

    fn pane(
        &self,
        session: &ListedSession,
        list: impl FnOnce() -> Result<Vec<Pane>>,
    ) -> Result<Option<Pane>> {
        Ok(self.locate(session, list)?.map(|located| located.pane))
    }

    fn own_pane(
        &self,
        session: &ListedSession,
        list: impl FnOnce() -> Result<Vec<Pane>>,
    ) -> Result<Option<Pane>> {
        Ok(self
            .locate(session, list)?
            .filter(|located| located.own_content)
            .map(|located| located.pane))
    }
}
