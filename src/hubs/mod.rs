//! Hosts that run agent sessions and can reach them without the agent's help.
//! A hub supplies the default behaviour of each session feature; a provider
//! decides whether to delegate to it or use its own native support.
use std::fmt::Debug;

use anyhow::Result;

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
    let alive = session.pid.is_some_and(process::pid_alive)
        || session.pane_pid.is_some_and(process::pid_alive);
    if alive && !tmux.hosts(session) && crate::herdr::available() && crate::herdr::running() {
        let herdr = Herdr::lookup();
        if herdr.hosts(session) {
            return Box::new(herdr);
        }
    }
    Box::new(tmux)
}
