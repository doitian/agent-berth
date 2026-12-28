//! Block until a session ends a turn. `status` is a level, so a turn shorter
//! than a poll interval never shows there; the monotonic `turns_ended`
//! counter does, compared against a baseline taken before the turn began.
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::db;
use crate::duration::format_duration;
use crate::ipc::{self, WatchClient, WatchEvent};
use crate::paths::Context as AppContext;
use crate::pick;
use crate::status::{AgentStatus, Source};
use crate::store::{ListedSession, PLUGIN_STALE, SessionKind, now_ms};

const POLL: Duration = Duration::from_millis(500);
const LIVENESS_CHECK: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// A turn ended after the baseline and the session is not busy.
    Done,
    /// The session is blocked on a permission prompt or a question.
    Waiting,
    /// The session exited or is no longer active.
    Gone,
    Timeout,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Waiting => "waiting",
            Self::Gone => "gone",
            Self::Timeout => "timeout",
        }
    }

    pub fn exit_code(self) -> i32 {
        match self {
            Self::Done => 0,
            Self::Waiting => 2,
            Self::Gone => 3,
            Self::Timeout => 4,
        }
    }
}

/// Waits for the session with stable id `id`. The baseline is `after` when
/// given, otherwise the session's `turns_ended` as it is now.
pub fn run(ctx: &AppContext, id: &str, after: Option<u64>, timeout: Duration) -> Result<Outcome> {
    let sessions = db::query_stored(ctx)?;
    let session = pick::by_id(&sessions, id)?.clone();
    let baseline = after.unwrap_or(session.turns_ended);
    wait_for(ctx, &session, baseline, timeout)
}

/// Waits until the session ends a turn past `baseline`, blocks, goes away,
/// or `timeout` passes. Uses server `Watch` subscriptions to block with ~0%
/// idle CPU and checks local process liveness without polling full snapshots.
/// Prints the outcome word on stdout and the reason on stderr, so scripts
/// read stdout alone.
pub fn wait_for(
    ctx: &AppContext,
    session: &ListedSession,
    baseline: u64,
    timeout: Duration,
) -> Result<Outcome> {
    let deadline = Instant::now() + timeout;
    let mut client = WatchClient::connect(ctx, ipc::DEFAULT_TIMEOUT).ok();
    let mut latest;
    let outcome = 'outer: loop {
        let (sessions, mut seq) = fetch_stored(ctx, &mut client)?;
        latest = sessions.into_iter().find(|candidate| {
            candidate.provider == session.provider && candidate.session_id == session.session_id
        });
        if let Some(outcome) = check(latest.as_ref(), baseline, now_ms()) {
            break outcome;
        }
        loop {
            let now = Instant::now();
            if now >= deadline {
                break 'outer Outcome::Timeout;
            }
            let remaining = deadline - now;
            if let (Some(watch), Some(cur_seq)) = (client.as_mut(), seq) {
                let slice = watch_slice(latest.as_ref(), remaining, now_ms());
                match watch.watch(Some(cur_seq), slice) {
                    Ok(WatchEvent::Changed(_)) => break,
                    Ok(WatchEvent::Timeout(next_seq)) => {
                        seq = Some(next_seq);
                        if Instant::now() >= deadline {
                            break 'outer Outcome::Timeout;
                        }
                        // Check local process liveness / staleness without
                        // requesting a full `ListStored` snapshot. Re-fetch
                        // once when the session appears dead so a final `Stop`
                        // hook can still win as `Done`.
                        if latest.as_ref().is_some_and(|s| !s.is_active(now_ms())) {
                            break;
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
    };
    eprintln!(
        "{}",
        describe(outcome, session, latest.as_ref(), baseline, timeout)
    );
    println!("{}", outcome.as_str());
    Ok(outcome)
}

fn fetch_stored(
    ctx: &AppContext,
    client: &mut Option<WatchClient>,
) -> Result<(Vec<ListedSession>, Option<u64>)> {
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

/// How long `Watch` can sleep before checking local liveness without polling
/// the server. Persistent plugin connections and desktop sessions report exit
/// through the server, so they sleep for the full remaining timeout.
fn watch_slice(session: Option<&ListedSession>, remaining: Duration, now: u64) -> Duration {
    let Some(session) = session else {
        return remaining.min(LIVENESS_CHECK);
    };
    match session.kind {
        SessionKind::Plugin => {
            if session.connected {
                remaining
            } else if session.pid.is_some() {
                remaining.min(LIVENESS_CHECK)
            } else {
                let stale_at = session
                    .last_report_ms
                    .saturating_add(PLUGIN_STALE.as_millis() as u64)
                    .saturating_add(1);
                let until_stale = Duration::from_millis(stale_at.saturating_sub(now));
                remaining.min(until_stale.max(Duration::from_millis(1)))
            }
        }
        SessionKind::Hook => {
            if session.source == Source::Desktop || session.pid.is_none() {
                remaining
            } else {
                remaining.min(LIVENESS_CHECK)
            }
        }
    }
}

/// What one check settles, if anything. A finished turn wins over an exited
/// session, since its output is there to read; a dead session wins over a
/// stale `waiting` level that no process will ever answer.
fn check(session: Option<&ListedSession>, baseline: u64, now: u64) -> Option<Outcome> {
    let Some(session) = session else {
        return Some(Outcome::Gone);
    };
    if session.turns_ended > baseline && !session.status.is_busy() {
        return Some(Outcome::Done);
    }
    if session.exited || !session.is_active(now) {
        return Some(Outcome::Gone);
    }
    if session.status == AgentStatus::Waiting {
        return Some(Outcome::Waiting);
    }
    None
}

fn describe(
    outcome: Outcome,
    session: &ListedSession,
    latest: Option<&ListedSession>,
    baseline: u64,
    timeout: Duration,
) -> String {
    let name = format!("{} {}", session.provider, session.id());
    let ended = latest.map_or(session.turns_ended, |latest| latest.turns_ended);
    match outcome {
        Outcome::Done => format!("{name} ended a turn (turns_ended {ended}, was {baseline})"),
        Outcome::Waiting => format!("{name} is waiting on a permission prompt or a question"),
        Outcome::Gone => match latest {
            Some(latest) if latest.exited => format!("{name} has exited"),
            Some(_) => format!("{name} is no longer active"),
            None => format!("{name} is no longer stored"),
        },
        Outcome::Timeout => {
            let status = latest.map_or("unknown", |latest| latest.status.as_str());
            format!(
                "{name} did not end a turn within {} (status {status}, turns_ended {ended}, was {baseline})",
                format_duration(timeout)
            )
        }
    }
}

#[cfg(test)]
#[path = "wait_tests.rs"]
mod tests;
