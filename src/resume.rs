use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;

use crate::db;
use crate::herdr;
use crate::host::{self, Host};
use crate::paths::{self, Context};
use crate::pick;
use crate::status::Source;
use crate::store::ListedSession;
use crate::tmux;

pub fn run(
    ctx: &Context,
    idle: Option<Duration>,
    pattern: Option<String>,
    here: bool,
    dry_run: bool,
) -> Result<()> {
    let mut sessions = db::query_sessions(ctx, true, idle)?;
    if here {
        sessions.retain(|session| session.cwd.as_deref().is_some_and(paths::is_current_dir));
    }
    if sessions.is_empty() {
        println!("No resumable sessions.");
        return Ok(());
    }

    let sessions = match pattern {
        Some(pattern) => match pick::single(&sessions, &pattern)? {
            Some(session) => vec![session],
            None => return Ok(()),
        },
        None => sessions,
    };

    let mut by_cwd: BTreeMap<PathBuf, Vec<&ListedSession>> = BTreeMap::new();
    let mut skipped = Vec::new();
    for session in &sessions {
        if session.source == Source::Desktop {
            skipped.push(session);
            continue;
        }
        let cwd = PathBuf::from(session.cwd.as_deref().unwrap_or(""));
        by_cwd.entry(cwd).or_default().push(session);
    }

    for session in skipped {
        println!(
            "skipping desktop {} {}",
            session.provider, session.session_id
        );
    }

    let host = host::for_spawn()?;
    if !dry_run && !by_cwd.is_empty() {
        match host {
            Host::Tmux if !tmux::available() => {
                anyhow::bail!("tmux is required to resume CLI sessions");
            }
            Host::Herdr if !herdr::available() => {
                anyhow::bail!("herdr-core is required to resume CLI sessions");
            }
            _ => {}
        }
    }

    let mut first_tmux = None;
    let mut first_herdr = None;
    for (cwd, group) in &by_cwd {
        let session_name = if host == Host::Tmux {
            if dry_run {
                tmux::session_name(cwd)
            } else {
                tmux::ensure_session(cwd)?
            }
        } else {
            String::new()
        };
        if host == Host::Tmux && first_tmux.is_none() {
            first_tmux = Some(session_name.clone());
        }
        for session in group {
            let window = window_name(session);
            if dry_run {
                match host {
                    Host::Tmux => println!(
                        "resume {} {} in tmux {session_name} window {window} ({})",
                        session.provider,
                        session.session_id,
                        cwd.display()
                    ),
                    Host::Herdr => println!(
                        "resume {} {} in herdr terminal {window} ({})",
                        session.provider,
                        session.session_id,
                        cwd.display()
                    ),
                }
                continue;
            }
            match host {
                Host::Tmux => {
                    tmux::new_window(&session_name, &window, cwd, &session.cmdline)?;
                    db::mark_resumed(ctx, &session.provider, &session.session_id)?;
                    println!(
                        "resumed {} {} in tmux {session_name} window {window}",
                        session.provider, session.session_id
                    );
                }
                Host::Herdr => {
                    let address = herdr::spawn(&window, cwd, &session.cmdline, &[])?;
                    if first_herdr.is_none() {
                        first_herdr = Some(address.clone());
                    }
                    db::mark_resumed(ctx, &session.provider, &session.session_id)?;
                    println!(
                        "resumed {} {} in herdr terminal {address}",
                        session.provider, session.session_id
                    );
                }
            }
        }
    }

    if dry_run {
        return Ok(());
    }
    match host {
        Host::Tmux => match first_tmux {
            Some(name) => attach_if_interactive(&name),
            None => Ok(()),
        },
        Host::Herdr => match first_herdr {
            Some(address) => herdr::attach_if_interactive(&address),
            None => Ok(()),
        },
    }
}

/// Brings `session` up in this terminal, or switches to it inside tmux, when
/// a person is watching; scripts only start the windows.
pub(crate) fn attach_if_interactive(session: &str) -> Result<()> {
    if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        tmux::attach_or_switch(session)?;
    }
    Ok(())
}

pub(crate) fn window_name(session: &ListedSession) -> String {
    let short = session
        .session_id
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .take(8)
        .collect::<String>();
    let name = format!("{}-{short}", session.provider);
    name.chars().take(24).collect()
}
