use std::time::Duration;

use anyhow::Result;

use crate::host;
use crate::hubs::tmux::showing_pane;
use crate::paths::Context;
use crate::process;
use crate::store::{ListedSession, now_ms};
use crate::tmux::Pane;
use crate::{db, list, pick};

pub fn run(
    ctx: &Context,
    patterns: &[String],
    created_in: Option<Duration>,
    delegated_by: Option<&str>,
    tmux_pane: Option<&str>,
    json: bool,
) -> Result<()> {
    let mut sessions = filter(
        db::query_stored(ctx)?,
        patterns,
        created_in,
        delegated_by,
        now_ms(),
    );
    let processes = process::Table::default();
    let panes = match tmux_pane {
        Some(pane_id) => {
            let panes = host::list_panes();
            sessions = showing_with_processes(
                sessions,
                &panes,
                pane_id.trim(),
                std::process::id(),
                &processes,
            );
            Some(panes)
        }
        None => None,
    };
    if json {
        let json = match &panes {
            Some(panes) => list::to_json_with_panes_and_processes(&sessions, panes, &processes)?,
            None => list::to_json(&sessions)?,
        };
        println!("{json}");
    } else if sessions.is_empty() {
        println!("No matching sessions.");
    } else {
        list::print_table(&sessions, true)?;
    }
    Ok(())
}

fn filter(
    mut sessions: Vec<ListedSession>,
    patterns: &[String],
    created_in: Option<Duration>,
    delegated_by: Option<&str>,
    now: u64,
) -> Vec<ListedSession> {
    sessions.retain(|session| !session.hidden);
    if let Some(window) = created_in {
        let cutoff = u128::from(now).saturating_sub(window.as_millis()) as u64;
        sessions.retain(|session| session.created_ms >= cutoff && session.created_ms <= now);
    }
    if let Some(delegator) = delegated_by.map(str::trim) {
        sessions.retain(|session| {
            session
                .delegator
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(delegator))
        });
    }
    let mut sessions = pick::filter(&sessions, patterns);
    sessions.sort_by(|a, b| {
        b.created_ms
            .cmp(&a.created_ms)
            .then_with(|| (&a.provider, &a.session_id).cmp(&(&b.provider, &b.session_id)))
    });
    sessions
}

/// Sessions that the terminal pane `pane_id` shows right now. A session
/// hosted there only as a background tab, or one that has ended, is left out.
#[cfg(test)]
fn showing(
    sessions: Vec<ListedSession>,
    panes: &[Pane],
    pane_id: &str,
    me: u32,
) -> Vec<ListedSession> {
    showing_with_processes(sessions, panes, pane_id, me, &process::Table::default())
}

fn showing_with_processes(
    sessions: Vec<ListedSession>,
    panes: &[Pane],
    pane_id: &str,
    me: u32,
    processes: &process::Table,
) -> Vec<ListedSession> {
    sessions
        .into_iter()
        .filter(|session| {
            showing_pane(session, panes, me, processes).is_some_and(|pane| pane.id == pane_id)
        })
        .collect()
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
