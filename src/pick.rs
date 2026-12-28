use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::git;
use crate::paths;
use crate::store::ListedSession;

/// Pre-tokenized, ASCII-lowercased search query shared across sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Query {
    terms: Vec<String>,
}

impl Query {
    pub(crate) fn new(patterns: &[String]) -> Self {
        Self {
            terms: terms(patterns),
        }
    }

    pub(crate) fn from_str(pattern: &str) -> Self {
        Self {
            terms: pattern
                .split_whitespace()
                .map(str::to_ascii_lowercase)
                .collect(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    /// Checks in-memory fields first so sessions that already match never
    /// touch the filesystem for `git::branch`, and invokes `branch_matches` at
    /// most once per session only for terms not found in memory.
    pub(crate) fn matches_with(
        &self,
        session: &ListedSession,
        branch_matches: impl FnOnce(&str, &mut dyn FnMut(&str) -> bool) -> bool,
    ) -> bool {
        if self.terms.is_empty() {
            return true;
        }
        let cwd = session.cwd.as_deref().unwrap_or("");
        let folder = folder_name(cwd);
        let mut id: Option<String> = None;
        let mut needs_branch: Vec<&str> = Vec::new();

        for term in &self.terms {
            let term = term.as_str();
            if in_memory_match(session, cwd, folder.as_deref(), &mut id, term) {
                continue;
            }
            if cwd.is_empty() {
                return false;
            }
            needs_branch.push(term);
        }

        if needs_branch.is_empty() {
            return true;
        }
        branch_matches(cwd, &mut |branch| {
            needs_branch
                .iter()
                .all(|term| contains_ignore_ascii_case(branch, term))
        })
    }
}

/// Per-cwd cache of `git::branch` lookups for batch CLI filtering and display.
#[derive(Default)]
pub(crate) struct BranchCache {
    entries: HashMap<String, Option<String>>,
}

impl BranchCache {
    pub(crate) fn branch(&mut self, cwd: &str) -> Option<&str> {
        if cwd.is_empty() {
            return None;
        }
        if !self.entries.contains_key(cwd) {
            let branch = git::branch(Path::new(cwd));
            self.entries.insert(cwd.to_string(), branch);
        }
        self.entries.get(cwd).and_then(Option::as_deref)
    }
}

pub fn single(sessions: &[ListedSession], pattern: &str) -> Result<Option<ListedSession>> {
    let candidates = filter(sessions, &[pattern.to_string()]);
    if candidates.is_empty() {
        bail!("no session matches {pattern:?}");
    }
    if candidates.len() == 1 {
        return Ok(candidates.into_iter().next());
    }
    Ok(select(&candidates, &[pattern.to_string()], false)?
        .into_iter()
        .next())
}

/// The session whose stable id is exactly `id`, for commands that act on one
/// session and must not guess from a pattern.
pub fn by_id<'a>(sessions: &'a [ListedSession], id: &str) -> Result<&'a ListedSession> {
    let id = id.trim();
    let matches: Vec<&ListedSession> = sessions
        .iter()
        .filter(|session| session.id().eq_ignore_ascii_case(id))
        .collect();
    match matches.as_slice() {
        [] => bail!("no session with ID {id:?}"),
        [only] => Ok(*only),
        _ => {
            let listed: Vec<String> = matches
                .iter()
                .map(|session| format!("{} {}", session.provider, session.session_id))
                .collect();
            bail!("ID {id:?} matches several sessions: {}", listed.join(", "));
        }
    }
}

/// The session whose stable id is exactly `selector`, else the one `single`
/// picks for it as a pattern. An id also matches as text inside other
/// sessions' ids, titles, and paths, which would otherwise open the picker.
pub fn single_by_id(sessions: &[ListedSession], selector: &str) -> Result<Option<ListedSession>> {
    match by_id(sessions, selector) {
        Ok(session) => Ok(Some(session.clone())),
        Err(_) => single(sessions, selector),
    }
}

pub fn multi(sessions: &[ListedSession], patterns: &[String]) -> Result<Vec<ListedSession>> {
    let candidates = filter(sessions, patterns);
    if candidates.is_empty() {
        bail!("no sessions match");
    }
    select(&candidates, patterns, true)
}

pub(crate) fn filter(sessions: &[ListedSession], patterns: &[String]) -> Vec<ListedSession> {
    let query = Query::new(patterns);
    if query.is_empty() {
        return sessions.to_vec();
    }
    let mut branches = BranchCache::default();
    sessions
        .iter()
        .filter(|session| {
            query.matches_with(session, |cwd, pred| branches.branch(cwd).is_some_and(pred))
        })
        .cloned()
        .collect()
}

fn terms(patterns: &[String]) -> Vec<String> {
    patterns
        .iter()
        .flat_map(|pattern| pattern.split_whitespace())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn in_memory_match(
    session: &ListedSession,
    cwd: &str,
    folder: Option<&str>,
    id: &mut Option<String>,
    term: &str,
) -> bool {
    contains_ignore_ascii_case(&session.provider, term)
        || contains_ignore_ascii_case(&session.session_id, term)
        || contains_ignore_ascii_case(session.status.as_str(), term)
        || session
            .title
            .as_deref()
            .is_some_and(|title| contains_ignore_ascii_case(title, term))
        || session
            .memo
            .as_deref()
            .is_some_and(|memo| contains_ignore_ascii_case(memo, term))
        || contains_ignore_ascii_case(cwd, term)
        || folder.is_some_and(|name| contains_ignore_ascii_case(name, term))
        || session
            .delegator
            .as_deref()
            .is_some_and(|delegator| contains_ignore_ascii_case(delegator, term))
        || contains_ignore_ascii_case(id.get_or_insert_with(|| session.id()), term)
}

fn contains_ignore_ascii_case(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|window| {
        window
            .iter()
            .zip(n)
            .all(|(&hb, &nb)| hb.to_ascii_lowercase() == nb)
    })
}

fn select(
    sessions: &[ListedSession],
    patterns: &[String],
    multi: bool,
) -> Result<Vec<ListedSession>> {
    if !paths::on_path("fzf") {
        bail!("fzf is required to select a session");
    }
    let mut branches = BranchCache::default();
    let lines: Vec<String> = sessions
        .iter()
        .enumerate()
        .map(|(index, session)| {
            format!(
                "{index}\t{}",
                display_line_with_cache(session, &mut branches)
            )
        })
        .collect();
    let selected = run_fzf(&lines, patterns, multi)?;
    let mut out = Vec::new();
    for line in selected {
        let index: usize = line
            .split('\t')
            .next()
            .unwrap_or_default()
            .parse()
            .with_context(|| format!("invalid session selection {line:?}"))?;
        if let Some(session) = sessions.get(index) {
            out.push(session.clone());
        }
    }
    Ok(out)
}

#[cfg(test)]
fn display_line(session: &ListedSession) -> String {
    display_line_with_cache(session, &mut BranchCache::default())
}

fn display_line_with_cache(session: &ListedSession, branches: &mut BranchCache) -> String {
    let cwd = session.cwd.as_deref().unwrap_or("");
    let branch = branches.branch(cwd).unwrap_or("-");
    let folder = folder_name(cwd).unwrap_or_else(|| "-".into());
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}",
        session.id(),
        session.provider,
        session.status.as_str(),
        session.session_id,
        session.picker_title(),
        folder,
        branch,
    )
}

fn folder_name(cwd: &str) -> Option<String> {
    Path::new(cwd)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

fn run_fzf(lines: &[String], patterns: &[String], multi: bool) -> Result<Vec<String>> {
    let mut command = Command::new("fzf");
    command.args(fzf_args(patterns, multi));
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("run fzf")?;
    if let Some(mut stdin) = child.stdin.take() {
        for line in lines {
            writeln!(stdin, "{line}")?;
        }
    }
    let output = child.wait_with_output().context("wait for fzf")?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect())
}

fn fzf_args(patterns: &[String], multi: bool) -> Vec<String> {
    let mut args: Vec<String> = ["--delimiter", "\t", "--with-nth", "2..", "--ansi"]
        .into_iter()
        .map(str::to_string)
        .collect();
    args.push(if multi { "--multi".into() } else { "+m".into() });
    let query = patterns.join(" ");
    if !query.is_empty() {
        args.push("-q".into());
        args.push(query);
    }
    args
}

#[cfg(test)]
#[path = "pick_tests.rs"]
mod tests;
