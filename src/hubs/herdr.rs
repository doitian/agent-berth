//! Sessions running in herdr-core terminals, reached through the `hc` CLI.
use std::sync::OnceLock;

use anyhow::{Context as _, Result, anyhow, bail};

use super::tmux::resolve_session_pane;
use super::{Hub, Preview};
use crate::herdr;
use crate::paths::Context as AppContext;
use crate::process;
use crate::store::ListedSession;
use crate::tmux::Pane;
use crate::transcript::Conversation;

#[derive(Debug)]
pub struct Herdr {
    /// Listed on first use, so a hub that is never asked for a terminal runs
    /// no hc commands. Errors are kept as text to report on every use.
    panes: OnceLock<Result<Vec<Pane>, String>>,
}

impl Herdr {
    pub fn lookup() -> Self {
        Self {
            panes: OnceLock::new(),
        }
    }

    #[cfg(test)]
    fn with_panes(panes: Vec<Pane>) -> Self {
        Self {
            panes: OnceLock::from(Ok(panes)),
        }
    }

    fn locate(&self, session: &ListedSession) -> Result<Option<(Pane, bool)>> {
        let panes = self
            .panes
            .get_or_init(|| herdr::list_panes().map_err(|error| format!("{error:#}")));
        let panes = panes.as_ref().map_err(|error| anyhow!("{error}"))?;
        Ok(resolve_session_pane(panes, session, std::process::id())
            .map(|resolved| (resolved.pane.clone(), resolved.own_content)))
    }

    fn pane(&self, session: &ListedSession) -> Result<Option<Pane>> {
        Ok(self.locate(session)?.map(|(pane, _)| pane))
    }

    fn own_pane(&self, session: &ListedSession) -> Result<Option<Pane>> {
        Ok(self
            .locate(session)?
            .filter(|(_, own_content)| *own_content)
            .map(|(pane, _)| pane))
    }
}

impl Hub for Herdr {
    fn hosts(&self, session: &ListedSession) -> bool {
        self.pane(session).is_ok_and(|pane| pane.is_some())
    }

    fn focus(&self, _ctx: &AppContext, session: &ListedSession) -> Result<()> {
        let pane = self
            .pane(session)?
            .context("selected session is not in a herdr terminal")?;
        herdr::attach(&pane.id)
    }

    /// Attaching takes over this terminal, so a full-screen caller must run
    /// it on its own thread and release the terminal first.
    fn focus_in_foreground(&self, session: &ListedSession) -> bool {
        self.hosts(session)
    }

    fn send(&self, session: &ListedSession, message: &str) -> Result<()> {
        if !session.pid.is_some_and(process::pid_alive)
            && !session.pane_pid.is_some_and(process::pid_alive)
        {
            bail!(
                "{} {} has no command to receive a message and is not running in a herdr terminal",
                session.provider,
                session.session_id
            );
        }
        let pane = self.own_pane(session)?.with_context(|| {
            format!(
                "{} {} is not the active session in a herdr terminal",
                session.provider, session.session_id
            )
        })?;
        herdr::send_message(&pane.id, message)
    }

    /// Best-effort transcript from the terminal, including scrollback.
    fn transcript(&self, session: &ListedSession) -> Result<Conversation> {
        let pane = self
            .pane(session)
            .context("herdr read")?
            .context("no herdr terminal found")?;
        let text = herdr::read_transcript(&pane.id).context("herdr read")?;
        Ok(Conversation::Text {
            text,
            origin: format!("herdr terminal {}", pane.id),
        })
    }

    fn preview(&self, _ctx: &AppContext, session: &ListedSession) -> Option<Preview> {
        self.own_pane(session).ok().flatten().map(Preview::Pane)
    }
}

#[cfg(test)]
#[path = "herdr_tests.rs"]
mod tests;
