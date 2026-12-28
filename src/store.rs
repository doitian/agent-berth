use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::process::pid_alive;
use crate::providers;
use crate::status::{
    AgentSession, AgentStatus, Source, cwd_field, string_field, title_field, u32_field,
};

pub const PLUGIN_STALE: Duration = Duration::from_secs(5);
pub const SESSION_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// High bit of a removal timestamp. Millisecond timestamps do not reach it.
const MANUAL_REMOVAL: u64 = 1 << 63;

pub fn pack_removal(at_ms: u64, manual: bool) -> u64 {
    let at = at_ms & !MANUAL_REMOVAL;
    if manual { at | MANUAL_REMOVAL } else { at }
}

fn removal_at(packed: u64) -> u64 {
    packed & !MANUAL_REMOVAL
}

fn packed_manual(packed: u64) -> bool {
    packed & MANUAL_REMOVAL != 0
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookDelta {
    pub provider: String,
    pub upserted: Vec<String>,
    pub removed: Vec<String>,
    pub prune_stale: bool,
    pub cleared_removed: Vec<String>,
}

impl HookDelta {
    pub fn has_changes(&self) -> bool {
        !self.upserted.is_empty()
            || !self.removed.is_empty()
            || self.prune_stale
            || !self.cleared_removed.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotDelta {
    pub provider: String,
    pub instance: String,
    pub snapshot_changed: bool,
    pub hosted_changed: bool,
    pub turns_changed: Vec<String>,
    pub delegators_changed: Vec<String>,
    pub cleared_removed: Vec<String>,
}

impl SnapshotDelta {
    pub fn has_changes(&self) -> bool {
        self.snapshot_changed
            || self.hosted_changed
            || !self.turns_changed.is_empty()
            || !self.delegators_changed.is_empty()
            || !self.cleared_removed.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Hooks(HookDelta),
    Snapshot(SnapshotDelta),
}

impl Change {
    pub fn has_persistent_changes(&self) -> bool {
        match self {
            Self::Hooks(delta) => delta.has_changes(),
            Self::Snapshot(delta) => delta.has_changes(),
        }
    }

    pub fn is_hooks(&self) -> bool {
        matches!(self, Self::Hooks(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionKind {
    Hook,
    Plugin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSnapshot {
    #[serde(default)]
    pub status: BTreeMap<String, String>,
    #[serde(default)]
    pub blocking: Vec<String>,
    #[serde(default)]
    pub titles: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub cmdline: Vec<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub created_ms: u64,
    #[serde(default)]
    pub last_report_ms: u64,
    /// Session shown in front of the reporting process, when the report comes
    /// from a TUI that hosts sessions as tabs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub front: Option<String>,
    /// Sessions hosted as tabs by the reporting process. `None` for reporters
    /// without tabs, such as the OpenCode server plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tabs: Option<Vec<String>>,
    /// Whether the reporting process is the agent's desktop app. Its sessions
    /// are focused in the app rather than resumed in a terminal.
    #[serde(default)]
    pub desktop: bool,
    /// True once a persistent plugin connection has closed with EOF.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exited: bool,
}

impl PluginSnapshot {
    pub(crate) fn same_persistent_state(&self, other: &Self) -> bool {
        self.status == other.status
            && self.blocking == other.blocking
            && self.titles == other.titles
            && self.cwd == other.cwd
            && self.cmdline == other.cmdline
            && self.pid == other.pid
            && self.created_ms == other.created_ms
            && (self.last_report_ms == 0) == (other.last_report_ms == 0)
            && self.front == other.front
            && self.tabs == other.tabs
            && self.desktop == other.desktop
            && self.exited == other.exited
    }
}

/// Turn edges seen for a plugin session, which reports levels rather than
/// events: a busy report after an idle one starts a turn, and the reverse
/// ends one. Hook sessions count their own in [`AgentSession`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCounts {
    #[serde(default)]
    pub started: u64,
    #[serde(default)]
    pub ended: u64,
    /// Whether the latest report showed the session busy.
    #[serde(default)]
    pub busy: bool,
}

impl TurnCounts {
    fn report(&mut self, busy: bool) {
        if busy && !self.busy {
            self.started += 1;
        } else if !busy && self.busy {
            self.ended += 1;
        }
        self.busy = busy;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub last_heartbeat_ms: u64,
    #[serde(default)]
    pub previous_heartbeat_ms: Option<u64>,
    #[serde(default)]
    pub hooks: BTreeMap<String, BTreeMap<String, AgentSession>>,
    #[serde(default)]
    pub snapshots: BTreeMap<String, BTreeMap<String, PluginSnapshot>>,
    /// Hidden session ids per provider. The value is a packed timestamp: the
    /// high bit marks a user removal (`rm`), which stays so an idle or done
    /// report cannot undo it. Without the bit, `resume` hid the row only until
    /// the next report.
    #[serde(default)]
    pub removed: BTreeMap<String, BTreeMap<String, u64>>,
    /// Session ids a provider hides while idle or done, such as archived
    /// DeepSeek Harness sessions. Re-read from disk; not persisted.
    #[serde(skip)]
    pub(crate) quiet: BTreeMap<String, BTreeSet<String>>,
    /// User removals that have been running or waiting since the removal.
    /// Cleared when the session goes idle or done, so the row hides again
    /// without forgetting that it was removed.
    #[serde(skip)]
    pub(crate) revived: BTreeMap<String, BTreeSet<String>>,
    /// Sessions that have ever been reported as a hosted tab, per provider.
    /// Once hosted, a session stays listed only while a live host tabs it or
    /// it is busy; closing the tab or the host hides it for good.
    #[serde(default)]
    pub hosted: BTreeMap<String, BTreeSet<String>>,
    /// Live persistent plugin connections by provider and instance id -> conn_id.
    #[serde(skip)]
    pub(crate) connected: BTreeMap<String, BTreeMap<String, u64>>,
    /// User-set notes per session, shown instead of the detected title.
    #[serde(default)]
    pub memos: BTreeMap<String, BTreeMap<String, String>>,
    /// Turn counters of plugin sessions, per provider and session.
    #[serde(default)]
    pub turns: BTreeMap<String, BTreeMap<String, TurnCounts>>,
    /// Delegator ids of plugin sessions, per provider and session.
    #[serde(default)]
    pub delegators: BTreeMap<String, BTreeMap<String, String>>,
    /// Monotonic in-memory version bumped on every observable state change.
    #[serde(skip)]
    pub(crate) seq: u64,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            last_heartbeat_ms: now_ms(),
            previous_heartbeat_ms: None,
            hooks: BTreeMap::new(),
            snapshots: BTreeMap::new(),
            removed: BTreeMap::new(),
            quiet: BTreeMap::new(),
            revived: BTreeMap::new(),
            hosted: BTreeMap::new(),
            connected: BTreeMap::new(),
            memos: BTreeMap::new(),
            turns: BTreeMap::new(),
            delegators: BTreeMap::new(),
            seq: 0,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStats {
    pub provider: String,
    pub running: u64,
    pub waiting: u64,
    pub idle: u64,
    pub done: u64,
    pub total: u64,
}

impl ProviderStats {
    fn add(&mut self, status: AgentStatus) {
        match status {
            AgentStatus::Running => self.running += 1,
            AgentStatus::Waiting => self.waiting += 1,
            AgentStatus::Idle => self.idle += 1,
            AgentStatus::Done => self.done += 1,
        }
        self.total += 1;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListedSession {
    pub provider: String,
    pub session_id: String,
    pub status: AgentStatus,
    pub source: Source,
    pub cwd: Option<String>,
    pub cmdline: Vec<String>,
    pub pid: Option<u32>,
    pub created_ms: u64,
    pub last_report_ms: u64,
    pub kind: SessionKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exited: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_path: Option<String>,
    /// Process hosting the session's tab, when a plugin reported it. The
    /// session's own `pid` may be a shared server that never sits in a pane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_pid: Option<u32>,
    /// The hosting process shows this session in front, so pane content
    /// previewed for it is the session's own output.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub front: bool,
    /// The agent hosts sessions as tabs of a shared server, so `pid` is that
    /// server and only a live hosting tab (`pane_pid`) locates the session.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tabbed: bool,
    /// Turns seen starting since the session was first tracked. Monotonic,
    /// unlike `status`, so a turn shorter than a poll interval still shows.
    #[serde(default)]
    pub turns_started: u64,
    /// Turns seen ending; `wait` compares this against a baseline.
    #[serde(default)]
    pub turns_ended: u64,
    /// Stable id of the session that started this one with `new`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegator: Option<String>,
    /// Hidden by `rm`, an archive, or a pending resume. Only `stored()`
    /// returns these, so id lookups such as `wait` and `reply` still find them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// Whether the server currently holds an open persistent socket for this
    /// plugin session.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub connected: bool,
}

impl Store {
    pub fn on_server_start(&mut self) {
        let now = now_ms();
        if self.last_heartbeat_ms > 0 {
            self.previous_heartbeat_ms = Some(self.last_heartbeat_ms);
        }
        self.last_heartbeat_ms = now;
        self.seed_revived();
    }

    /// `revived` is not persisted, and reloaded snapshots already read as busy,
    /// so the next report would not count as a change into running. Treat a
    /// removed session that is busy at startup as shown, matching `rm`'s
    /// promise to list running and waiting sessions.
    fn seed_revived(&mut self) {
        let busy: Vec<(String, String)> = self
            .removed
            .iter()
            .flat_map(|(provider, sessions)| {
                sessions
                    .iter()
                    .filter(|(_, packed)| packed_manual(**packed))
                    .map(move |(sid, _)| (provider.clone(), sid.clone()))
            })
            .filter(|(provider, sid)| {
                self.hook_status(provider, sid).is_busy()
                    || self.snapshot_status(provider, sid).is_busy()
            })
            .collect();
        for (provider, sid) in busy {
            self.revived.entry(provider).or_default().insert(sid);
        }
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    pub(crate) fn bump_seq(&mut self) {
        self.seq = self.seq.wrapping_add(1);
    }

    pub fn heartbeat(&mut self) {
        self.last_heartbeat_ms = now_ms();
    }

    pub fn mark_connected(&mut self, provider: &str, instance: &str, conn_id: u64) -> bool {
        let prev = self
            .connected
            .entry(provider.to_string())
            .or_default()
            .insert(instance.to_string(), conn_id);
        if prev.is_none() {
            self.bump_seq();
            true
        } else {
            false
        }
    }

    pub fn is_connected(&self, provider: &str, instance: &str) -> bool {
        self.connected
            .get(provider)
            .is_some_and(|instances| instances.contains_key(instance))
    }

    /// Marks every plugin snapshot owned by `conn_id` as exited when its
    /// persistent connection closes. A newer connection that already replaced
    /// `conn_id` for the same `(provider, instance)` is left untouched.
    pub fn disconnect(&mut self, conn_id: u64) -> Vec<(String, String)> {
        let mut closed = Vec::new();
        for (provider, instances) in &mut self.connected {
            instances.retain(|instance, owner| {
                if *owner == conn_id {
                    closed.push((provider.clone(), instance.clone()));
                    false
                } else {
                    true
                }
            });
        }
        self.connected.retain(|_, instances| !instances.is_empty());
        let now = now_ms();
        let mut exited = Vec::new();
        for (provider, instance) in closed {
            if let Some(snapshot) = self
                .snapshots
                .get_mut(&provider)
                .and_then(|bucket| bucket.get_mut(&instance))
            {
                snapshot.exited = true;
                snapshot.last_report_ms = now;
                exited.push((provider, instance));
            }
        }
        if !exited.is_empty() {
            self.bump_seq();
        }
        exited
    }

    pub fn update(&mut self, provider: &str, payload: Value) -> Result<Change> {
        if !payload.is_object() {
            anyhow::bail!("provide a JSON object");
        }
        if payload.get("hook_event_name").is_some() || payload.get("hookEventName").is_some() {
            let sid = crate::status::session_key(&payload);
            let mut cleared_removed = Vec::new();
            if let Some(sid) = &sid
                && self.clear_if_resumed(provider, sid)
            {
                cleared_removed.push(sid.clone());
            }
            let before_status = sid
                .as_deref()
                .map(|sid| self.hook_status(provider, sid))
                .unwrap_or_default();
            let bucket = self.hooks.entry(provider.to_string()).or_default();
            let len_before = bucket.len();
            let before_session = sid.as_deref().and_then(|sid| bucket.get(sid).cloned());
            let had_sid = before_session.is_some();
            let ending = string_field(&payload, &["hook_event_name", "hookEventName"])
                .is_some_and(|name| name.eq_ignore_ascii_case("SessionEnd"));
            let ended = sid
                .as_ref()
                .filter(|_| ending)
                .and_then(|_| before_session.clone());
            providers::apply_hook(provider, bucket, &payload);
            if let (Some(sid), Some(mut session)) = (&sid, ended) {
                session.status = AgentStatus::Done;
                bucket.insert(sid.clone(), session);
            }
            if let Some(sid) = &sid
                && let Some(session) = bucket.get_mut(sid)
            {
                touch_session(session, &payload, provider);
            }
            let after_session = sid.as_deref().and_then(|sid| bucket.get(sid));
            let has_sid = after_session.is_some();
            let expected_len = len_before - usize::from(had_sid) + usize::from(has_sid);
            let prune_stale = bucket.len() != expected_len;
            let mut upserted = Vec::new();
            let mut removed = Vec::new();
            if let Some(sid) = &sid {
                match (before_session.as_ref(), after_session) {
                    (Some(before), Some(after)) => {
                        if !before.same_persistent_state(after) {
                            upserted.push(sid.clone());
                        }
                    }
                    (None, Some(_)) => upserted.push(sid.clone()),
                    (Some(_), None) => removed.push(sid.clone()),
                    (None, None) => {}
                }
            }
            if let Some(sid) = &sid {
                let after = self.hook_status(provider, sid);
                self.note_revival(provider, sid, before_status, after);
            }
            let delta = HookDelta {
                provider: provider.to_string(),
                upserted,
                removed,
                prune_stale,
                cleared_removed,
            };
            if delta.has_changes() {
                self.bump_seq();
            }
            return Ok(Change::Hooks(delta));
        }
        let instance = payload
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("provide a string id"))?;
        let raw_status = payload
            .get("status")
            .ok_or_else(|| anyhow::anyhow!("status must be an object"))?;
        let obj = raw_status
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("status must be an object"))?;
        let mut status = BTreeMap::new();
        for (sid, kind) in obj {
            let kind = kind
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("status values must be idle, busy, or retry"))?;
            if !matches!(kind, "idle" | "busy" | "retry") {
                anyhow::bail!("status values must be idle, busy, or retry");
            }
            status.insert(sid.clone(), kind.to_string());
        }
        let mut cleared_removed = Vec::new();
        for sid in status.keys() {
            if self.clear_if_resumed(provider, sid) {
                cleared_removed.push(sid.clone());
            }
        }
        let blocking = match payload.get("blocking") {
            None => Vec::new(),
            Some(Value::Array(items)) => {
                let mut out = Vec::new();
                for item in items {
                    let sid = item
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("blocking must be an array of strings"))?;
                    out.push(sid.to_string());
                }
                out
            }
            Some(_) => anyhow::bail!("blocking must be an array of strings"),
        };
        let titles = match payload.get("titles") {
            None => BTreeMap::new(),
            Some(Value::Object(items)) => {
                let mut out = BTreeMap::new();
                for (sid, title) in items {
                    let title = title
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("titles must be an object of strings"))?;
                    out.insert(sid.clone(), providers::normalize_title(provider, title));
                }
                out
            }
            Some(_) => anyhow::bail!("titles must be an object of strings"),
        };
        let pid = u32_field(&payload, &["pid"]).or_else(|| instance.parse().ok());
        let front = match payload.get("front") {
            None | Some(Value::Null) => None,
            Some(Value::String(sid)) => Some(sid.clone()),
            Some(_) => anyhow::bail!("front must be a string"),
        };
        let tabs = match payload.get("tabs") {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) => {
                let mut out = Vec::new();
                for item in items {
                    let sid = item
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("tabs must be an array of strings"))?;
                    out.push(sid.to_string());
                }
                Some(out)
            }
            Some(_) => anyhow::bail!("tabs must be an array of strings"),
        };
        let created_ms = self
            .snapshots
            .get(provider)
            .and_then(|instances| instances.get(instance))
            .map(|existing| existing.created_ms)
            .filter(|created| *created > 0)
            .unwrap_or_else(now_ms);
        let hosted_tabs = tabs.clone();
        let before: Vec<(String, AgentStatus)> = status
            .keys()
            .map(|sid| (sid.clone(), self.snapshot_status(provider, sid)))
            .collect();
        let mut turns_changed = Vec::new();
        {
            let turns = self.turns.entry(provider.to_string()).or_default();
            for (sid, kind) in &status {
                let busy = blocking.contains(sid) || matches!(kind.as_str(), "busy" | "retry");
                let entry = turns.entry(sid.clone());
                let prev = match &entry {
                    Entry::Occupied(occupied) => Some(*occupied.get()),
                    Entry::Vacant(_) => None,
                };
                let counts = entry.or_default();
                counts.report(busy);
                if prev != Some(*counts) {
                    turns_changed.push(sid.clone());
                }
            }
        }
        let mut delegators_changed = Vec::new();
        if let Some(delegator) = string_field(&payload, &["delegator"]) {
            let delegators = self.delegators.entry(provider.to_string()).or_default();
            for sid in status.keys().chain(tabs.iter().flatten()) {
                if delegators.get(sid).map(String::as_str) != Some(delegator) {
                    delegators.insert(sid.clone(), delegator.to_string());
                    delegators_changed.push(sid.clone());
                }
            }
        }
        let snapshot = PluginSnapshot {
            status,
            blocking,
            titles,
            cwd: cwd_field(&payload),
            cmdline: string_list(&payload, "cmdline"),
            pid,
            created_ms,
            last_report_ms: now_ms(),
            front,
            tabs,
            desktop: payload.get("source").and_then(Value::as_str) == Some("desktop"),
            exited: false,
        };
        let snapshot_changed = self
            .snapshots
            .get(provider)
            .and_then(|instances| instances.get(instance))
            .is_none_or(|prev| !prev.same_persistent_state(&snapshot));
        self.snapshots
            .entry(provider.to_string())
            .or_default()
            .insert(instance.to_string(), snapshot);
        for (sid, before) in before {
            let after = self.snapshot_status(provider, &sid);
            self.note_revival(provider, &sid, before, after);
        }
        let mut hosted_changed = false;
        if let Some(tabs) = hosted_tabs {
            let hosted = self.hosted.entry(provider.to_string()).or_default();
            for tab in tabs {
                hosted_changed |= hosted.insert(tab);
            }
        }
        let delta = SnapshotDelta {
            provider: provider.to_string(),
            instance: instance.to_string(),
            snapshot_changed,
            hosted_changed,
            turns_changed,
            delegators_changed,
            cleared_removed,
        };
        if delta.has_changes() {
            self.bump_seq();
        }
        Ok(Change::Snapshot(delta))
    }

    /// Hides a session the user removed. The mark stays, so a later idle or
    /// done report cannot bring the row back; it is listed again only while
    /// running or waiting.
    pub fn mark_removed(&mut self, provider: &str, session_id: &str) -> u64 {
        self.note_removal(provider, session_id, true)
    }

    /// Hides a session `resume` just launched, until its next report.
    pub fn mark_resumed(&mut self, provider: &str, session_id: &str) -> u64 {
        self.note_removal(provider, session_id, false)
    }

    fn note_removal(&mut self, provider: &str, session_id: &str, manual: bool) -> u64 {
        let packed = pack_removal(now_ms(), manual);
        self.removed
            .entry(provider.to_string())
            .or_default()
            .insert(session_id.to_string(), packed);
        if manual && let Some(bucket) = self.revived.get_mut(provider) {
            bucket.remove(session_id);
            if bucket.is_empty() {
                self.revived.remove(provider);
            }
        }
        self.bump_seq();
        packed
    }

    pub fn clear_removed(&mut self, provider: &str, session_id: &str) -> bool {
        if let Some(bucket) = self.removed.get_mut(provider) {
            let removed = bucket.remove(session_id).is_some();
            if bucket.is_empty() {
                self.removed.remove(provider);
            }
            return removed;
        }
        false
    }

    /// A resume's hide is lifted by the next report. A user removal is not.
    fn clear_if_resumed(&mut self, provider: &str, session_id: &str) -> bool {
        if !self.is_manual_removal(provider, session_id) {
            self.clear_removed(provider, session_id)
        } else {
            false
        }
    }

    pub fn is_removed(&self, provider: &str, session_id: &str) -> bool {
        self.removed
            .get(provider)
            .is_some_and(|bucket| bucket.contains_key(session_id))
    }

    pub fn is_manual_removal(&self, provider: &str, session_id: &str) -> bool {
        self.removed.get(provider).is_some_and(|bucket| {
            bucket
                .get(session_id)
                .is_some_and(|packed| packed_manual(*packed))
        })
    }

    pub fn refresh_quiet(&mut self, ctx: &crate::paths::Context) -> bool {
        self.set_quiet(read_quiet(ctx))
    }

    pub fn set_quiet(&mut self, quiet: BTreeMap<String, BTreeSet<String>>) -> bool {
        if self.quiet == quiet {
            return false;
        }
        self.quiet = quiet;
        self.bump_seq();
        true
    }

    fn is_quiet(&self, provider: &str, session_id: &str) -> bool {
        self.quiet
            .get(provider)
            .is_some_and(|ids| ids.contains(session_id))
    }

    /// User removals stay out until a later report shows them running or
    /// waiting, then hide again once that ends. Quieted ids, such as archived
    /// DeepSeek Harness sessions, follow the current status instead. A resume
    /// hide stays out until its report clears it.
    fn keep_status(&self, provider: &str, session_id: &str, status: AgentStatus) -> bool {
        if self.is_manual_removal(provider, session_id) {
            return status.is_busy() && self.is_revived(provider, session_id);
        }
        if self.is_quiet(provider, session_id) {
            return status.is_busy();
        }
        !self.is_removed(provider, session_id)
    }

    fn is_revived(&self, provider: &str, session_id: &str) -> bool {
        self.revived
            .get(provider)
            .is_some_and(|bucket| bucket.contains(session_id))
    }

    fn hook_status(&self, provider: &str, session_id: &str) -> AgentStatus {
        self.hooks
            .get(provider)
            .and_then(|bucket| bucket.get(session_id))
            .map(|session| session.status)
            .unwrap_or_default()
    }

    fn snapshot_live(
        &self,
        provider: &str,
        instance: &str,
        snapshot: &PluginSnapshot,
        now: u64,
    ) -> bool {
        if snapshot.exited {
            return false;
        }
        if self.is_connected(provider, instance) {
            return true;
        }
        match snapshot.pid {
            Some(pid) => pid_alive(pid),
            None => now.saturating_sub(snapshot.last_report_ms) <= PLUGIN_STALE.as_millis() as u64,
        }
    }

    /// Only live instances count; a crashed process's last snapshot can say
    /// busy for days.
    fn snapshot_status(&self, provider: &str, session_id: &str) -> AgentStatus {
        let now = now_ms();
        let live = self
            .snapshots
            .get(provider)
            .into_iter()
            .flat_map(|instances| instances.iter())
            .filter(|(instance, snapshot)| self.snapshot_live(provider, instance, snapshot, now))
            .map(|(_, snapshot)| snapshot);
        let mut status = AgentStatus::Idle;
        for snapshot in live {
            if snapshot.blocking.iter().any(|id| id == session_id) {
                return AgentStatus::Waiting;
            }
            if snapshot
                .status
                .get(session_id)
                .is_some_and(|kind| matches!(kind.as_str(), "busy" | "retry"))
            {
                status = AgentStatus::Running;
            }
        }
        status
    }

    /// Reports repeat the state they already sent, such as tool hooks
    /// mid-turn or plugin heartbeats, so only a change into running from
    /// idle, or into waiting, brings a removed session back.
    fn note_revival(
        &mut self,
        provider: &str,
        session_id: &str,
        before: AgentStatus,
        after: AgentStatus,
    ) {
        if !self.is_manual_removal(provider, session_id) {
            return;
        }
        let revives = match after {
            AgentStatus::Waiting => before != AgentStatus::Waiting,
            AgentStatus::Running => !before.is_busy(),
            AgentStatus::Idle | AgentStatus::Done => false,
        };
        let bucket = self.revived.entry(provider.to_string()).or_default();
        if revives {
            bucket.insert(session_id.to_string());
        } else if !after.is_busy() {
            bucket.remove(session_id);
        }
        if bucket.is_empty() {
            self.revived.remove(provider);
        }
    }

    /// An empty or whitespace-only memo clears the session's note.
    /// Returns true if the stored memo changed.
    pub fn set_memo(&mut self, provider: &str, session_id: &str, memo: &str) -> bool {
        let memo = normalize_memo(memo);
        if memo.is_empty() {
            if let Some(bucket) = self.memos.get_mut(provider) {
                let removed = bucket.remove(session_id).is_some();
                if bucket.is_empty() {
                    self.memos.remove(provider);
                }
                if removed {
                    self.bump_seq();
                }
                return removed;
            }
            return false;
        }
        if self.memo(provider, session_id) == Some(memo.as_str()) {
            return false;
        }
        self.memos
            .entry(provider.to_string())
            .or_default()
            .insert(session_id.to_string(), memo);
        self.bump_seq();
        true
    }

    pub fn memo(&self, provider: &str, session_id: &str) -> Option<&str> {
        self.memos
            .get(provider)
            .and_then(|bucket| bucket.get(session_id))
            .map(String::as_str)
    }

    pub fn apply_hooks_discovery(
        &mut self,
        provider: &str,
        f: impl FnOnce(&mut BTreeMap<String, AgentSession>) -> bool,
    ) -> Option<Change> {
        let bucket = self.hooks.entry(provider.to_string()).or_default();
        let before = bucket.clone();
        if !f(bucket) {
            return None;
        }
        let mut upserted = Vec::new();
        let mut removed = Vec::new();
        for (sid, after_session) in bucket.iter() {
            if before.get(sid) != Some(after_session) {
                upserted.push(sid.clone());
            }
        }
        for sid in before.keys() {
            if !bucket.contains_key(sid) {
                removed.push(sid.clone());
            }
        }
        if upserted.is_empty() && removed.is_empty() {
            return None;
        }
        self.bump_seq();
        Some(Change::Hooks(HookDelta {
            provider: provider.to_string(),
            upserted,
            removed,
            prune_stale: false,
            cleared_removed: Vec::new(),
        }))
    }

    pub fn discover(&mut self, ctx: &crate::paths::Context) -> bool {
        let mut changed = self.refresh_quiet(ctx);
        for provider in providers::all() {
            if let Some(discovery) = provider.discovery() {
                let bucket = self.hooks.entry(provider.name().into()).or_default();
                if discovery.discover(ctx, bucket) {
                    changed = true;
                }
            }
        }
        if changed {
            self.bump_seq();
        }
        changed
    }

    pub fn stored(&self) -> Vec<ListedSession> {
        self.listed_sessions(true)
    }

    pub fn listed(&self) -> Vec<ListedSession> {
        self.listed_sessions(false)
    }

    fn candidates(&self, include_closed: bool) -> Vec<Candidate<'_>> {
        let hosts = reporting_hosts(self);
        let mut best: BTreeMap<(&str, &str, SessionKind), Candidate<'_>> = BTreeMap::new();

        for (provider, sessions) in &self.hooks {
            for (sid, session) in sessions {
                let hidden = !self.keep_status(provider, sid, session.status);
                if !include_closed && (hidden || session.exited) {
                    continue;
                }
                let candidate = Candidate {
                    provider: provider.as_str(),
                    session_id: sid.as_str(),
                    kind: SessionKind::Hook,
                    status: session.status,
                    source: session.source,
                    pid: session.pid,
                    last_report_ms: session.last_report_ms,
                    parent_id: session.parent_id.as_deref(),
                    exited: session.exited,
                    pane_pid: None,
                    front: false,
                    tabbed: false,
                    hidden,
                    connected: false,
                    origin: CandidateSource::Hook(session),
                };
                insert_best(&mut best, candidate);
            }
        }

        for (provider, instances) in &self.snapshots {
            for (instance, snapshot) in instances {
                if !include_closed && snapshot.exited {
                    continue;
                }
                let connected = self.is_connected(provider, instance);
                let blocking: HashSet<&str> = if snapshot.blocking.is_empty() {
                    HashSet::new()
                } else {
                    snapshot.blocking.iter().map(String::as_str).collect()
                };
                let source = if snapshot.desktop {
                    Source::Desktop
                } else {
                    Source::Cli
                };
                for (sid, kind) in &snapshot.status {
                    let status = if blocking.contains(sid.as_str()) {
                        AgentStatus::Waiting
                    } else if matches!(kind.as_str(), "busy" | "retry") {
                        AgentStatus::Running
                    } else {
                        AgentStatus::Idle
                    };
                    let hidden = !self.keep_status(provider, sid, status);
                    if !include_closed && hidden {
                        continue;
                    }
                    let candidate = Candidate {
                        provider: provider.as_str(),
                        session_id: sid.as_str(),
                        kind: SessionKind::Plugin,
                        status,
                        source,
                        pid: snapshot.pid,
                        last_report_ms: snapshot.last_report_ms,
                        parent_id: None,
                        exited: snapshot.exited,
                        pane_pid: None,
                        front: false,
                        tabbed: false,
                        hidden,
                        connected,
                        origin: CandidateSource::Plugin(snapshot),
                    };
                    insert_best(&mut best, candidate);
                }
            }
        }

        let mut out = Vec::with_capacity(best.len());
        for mut candidate in best.into_values() {
            if candidate.kind == SessionKind::Plugin {
                let (pane_pid, front) =
                    attribute_host(candidate.provider, candidate.session_id, &hosts);
                candidate.pane_pid = pane_pid;
                candidate.front = front;
                candidate.tabbed = pane_pid.is_some()
                    || self.tabs_host(candidate.provider, candidate.session_id, &hosts);
            }
            // Closed tabs emit no session events; the hosting TUI's tab list is
            // the only removal signal. An idle session outside every live host's
            // tabs is a closed tab (or a finished headless run), so hide it once
            // hosting has marked it or while any live host reports for the
            // provider. Busy sessions keep running in the server even after
            // their tab closes.
            let keep_row = include_closed
                || (!candidate.exited
                    && (candidate.kind != SessionKind::Plugin
                        || candidate.status.is_busy()
                        || candidate.pane_pid.is_some()
                        || !candidate.tabbed));
            if keep_row {
                out.push(candidate);
            }
        }
        out
    }

    fn listed_sessions(&self, include_closed: bool) -> Vec<ListedSession> {
        self.candidates(include_closed)
            .into_iter()
            .map(|candidate| candidate.into_listed(self))
            .collect()
    }

    /// The session belongs to a TUI that hosts sessions as tabs: it has been
    /// hosted as one, or a live host reports tabs for its provider.
    fn tabs_host(&self, provider: &str, session_id: &str, hosts: &[SessionHost<'_>]) -> bool {
        let hosted_ever = self
            .hosted
            .get(provider)
            .is_some_and(|set| set.contains(session_id));
        hosted_ever || hosts.iter().any(|host| host.provider == provider)
    }

    pub fn active(&self) -> Vec<ListedSession> {
        let now = now_ms();
        self.candidates(false)
            .into_iter()
            .filter(|candidate| candidate.is_active(now))
            .map(|candidate| candidate.into_listed(self))
            .collect()
    }

    pub fn stats(&self) -> Vec<ProviderStats> {
        let now = now_ms();
        let mut by_provider: BTreeMap<&str, ProviderStats> = BTreeMap::new();
        for candidate in self.candidates(false) {
            if !candidate.is_active(now) {
                continue;
            }
            by_provider
                .entry(candidate.provider)
                .or_insert_with(|| ProviderStats {
                    provider: candidate.provider.to_string(),
                    ..ProviderStats::default()
                })
                .add(candidate.status);
        }
        by_provider.into_values().collect()
    }

    pub fn resumable(&self, idle: Option<Duration>) -> Vec<ListedSession> {
        let now = now_ms();
        self.stored()
            .into_iter()
            .filter(|session| session.is_resumable(self, now, idle))
            .collect()
    }

    pub fn prune(&mut self, now_ms: u64, retention: Duration) -> bool {
        let cutoff = now_ms.saturating_sub(retention.as_millis() as u64);
        let mut changed = false;

        for bucket in self.hooks.values_mut() {
            let before = bucket.len();
            bucket.retain(|_, session| {
                session.pid.is_some_and(pid_alive) || session.last_report_ms >= cutoff
            });
            changed |= bucket.len() != before;
        }
        self.hooks.retain(|_, bucket| !bucket.is_empty());

        for (provider, bucket) in &mut self.snapshots {
            let before = bucket.len();
            let connected = self.connected.get(provider);
            bucket.retain(|instance, snapshot| {
                connected.is_some_and(|live| live.contains_key(instance))
                    || (!snapshot.exited && snapshot.pid.is_some_and(pid_alive))
                    || snapshot.last_report_ms >= cutoff
            });
            changed |= bucket.len() != before;
        }
        self.snapshots.retain(|_, bucket| !bucket.is_empty());

        let mut live: BTreeSet<(String, String)> = BTreeSet::new();
        for (provider, bucket) in &self.hooks {
            for sid in bucket.keys() {
                live.insert((provider.clone(), sid.clone()));
            }
        }
        for (provider, bucket) in &self.snapshots {
            for snapshot in bucket.values() {
                for sid in snapshot.status.keys() {
                    live.insert((provider.clone(), sid.clone()));
                }
            }
        }
        for (provider, bucket) in self.removed.iter_mut() {
            let before = bucket.len();
            bucket.retain(|sid, packed| {
                if live.contains(&(provider.clone(), sid.clone())) {
                    return true;
                }
                // A user removal outlives a row the plugin stopped reporting,
                // such as an archived session that was cleared, so a later idle
                // report still knows it was deleted. It ages out with the same
                // retention as a dead session.
                packed_manual(*packed) && removal_at(*packed) >= cutoff
            });
            changed |= bucket.len() != before;
        }
        self.removed.retain(|_, bucket| !bucket.is_empty());
        let kept: BTreeSet<(String, String)> = self
            .removed
            .iter()
            .flat_map(|(provider, sessions)| {
                sessions
                    .keys()
                    .map(move |sid| (provider.clone(), sid.clone()))
            })
            .collect();
        self.revived.retain(|provider, bucket| {
            bucket.retain(|sid| kept.contains(&(provider.clone(), sid.clone())));
            !bucket.is_empty()
        });

        for (provider, set) in self.hosted.iter_mut() {
            let before = set.len();
            set.retain(|sid| live.contains(&(provider.clone(), sid.clone())));
            changed |= set.len() != before;
        }
        self.hosted.retain(|_, set| !set.is_empty());

        for (provider, bucket) in self.memos.iter_mut() {
            let before = bucket.len();
            bucket.retain(|sid, _| live.contains(&(provider.clone(), sid.clone())));
            changed |= bucket.len() != before;
        }
        self.memos.retain(|_, bucket| !bucket.is_empty());

        for (provider, bucket) in self.turns.iter_mut() {
            let before = bucket.len();
            bucket.retain(|sid, _| live.contains(&(provider.clone(), sid.clone())));
            changed |= bucket.len() != before;
        }
        self.turns.retain(|_, bucket| !bucket.is_empty());

        for (provider, bucket) in self.delegators.iter_mut() {
            let before = bucket.len();
            bucket.retain(|sid, _| live.contains(&(provider.clone(), sid.clone())));
            changed |= bucket.len() != before;
        }
        self.delegators.retain(|_, bucket| !bucket.is_empty());
        if changed {
            self.bump_seq();
        }
        changed
    }
}

enum CandidateSource<'a> {
    Hook(&'a AgentSession),
    Plugin(&'a PluginSnapshot),
}

struct Candidate<'a> {
    provider: &'a str,
    session_id: &'a str,
    kind: SessionKind,
    status: AgentStatus,
    source: Source,
    pid: Option<u32>,
    last_report_ms: u64,
    parent_id: Option<&'a str>,
    exited: bool,
    pane_pid: Option<u32>,
    front: bool,
    tabbed: bool,
    hidden: bool,
    connected: bool,
    origin: CandidateSource<'a>,
}

impl<'a> Candidate<'a> {
    fn is_active(&self, now_ms: u64) -> bool {
        is_session_active(
            self.exited,
            self.parent_id.is_some(),
            self.kind,
            self.source,
            self.status,
            self.pid,
            self.connected,
            self.last_report_ms,
            now_ms,
        )
    }

    fn into_listed(self, store: &Store) -> ListedSession {
        let memo = store
            .memo(self.provider, self.session_id)
            .map(str::to_string);
        match self.origin {
            CandidateSource::Hook(session) => {
                let cmdline = if session.cmdline.is_empty() {
                    providers::resume_cmd(self.provider, self.session_id)
                } else {
                    session.cmdline.clone()
                };
                ListedSession {
                    provider: self.provider.to_string(),
                    session_id: self.session_id.to_string(),
                    status: self.status,
                    source: self.source,
                    cwd: session.cwd.clone(),
                    cmdline,
                    pid: self.pid,
                    created_ms: created_or(session.created_ms, self.last_report_ms),
                    last_report_ms: self.last_report_ms,
                    kind: SessionKind::Hook,
                    parent_id: session.parent_id.clone(),
                    exited: self.exited,
                    title: session.title.clone(),
                    memo,
                    transcript_path: session.transcript_path.clone(),
                    pane_pid: None,
                    front: false,
                    tabbed: false,
                    turns_started: session.turns_started,
                    turns_ended: session.turns_ended,
                    delegator: session.delegator.clone(),
                    hidden: self.hidden,
                    connected: false,
                }
            }
            CandidateSource::Plugin(snapshot) => {
                let cmdline = if snapshot.cmdline.is_empty() {
                    providers::resume_cmd(self.provider, self.session_id)
                } else {
                    snapshot.cmdline.clone()
                };
                let counts = store
                    .turns
                    .get(self.provider)
                    .and_then(|bucket| bucket.get(self.session_id))
                    .copied()
                    .unwrap_or_default();
                let delegator = store
                    .delegators
                    .get(self.provider)
                    .and_then(|bucket| bucket.get(self.session_id))
                    .cloned();
                ListedSession {
                    provider: self.provider.to_string(),
                    session_id: self.session_id.to_string(),
                    status: self.status,
                    source: self.source,
                    cwd: snapshot.cwd.clone(),
                    cmdline,
                    pid: self.pid,
                    created_ms: created_or(snapshot.created_ms, self.last_report_ms),
                    last_report_ms: self.last_report_ms,
                    kind: SessionKind::Plugin,
                    parent_id: None,
                    exited: self.exited,
                    title: snapshot.titles.get(self.session_id).cloned(),
                    memo,
                    transcript_path: None,
                    pane_pid: self.pane_pid,
                    front: self.front,
                    tabbed: self.tabbed,
                    turns_started: counts.started,
                    turns_ended: counts.ended,
                    delegator,
                    hidden: self.hidden,
                    connected: self.connected,
                }
            }
        }
    }
}

fn insert_best<'a>(
    best: &mut BTreeMap<(&'a str, &'a str, SessionKind), Candidate<'a>>,
    candidate: Candidate<'a>,
) {
    let key = (candidate.provider, candidate.session_id, candidate.kind);
    match best.get(&key) {
        Some(existing)
            if (!existing.exited && candidate.exited)
                || (existing.exited == candidate.exited
                    && existing.last_report_ms >= candidate.last_report_ms) => {}
        _ => {
            best.insert(key, candidate);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn is_session_active(
    exited: bool,
    has_parent: bool,
    kind: SessionKind,
    source: Source,
    status: AgentStatus,
    pid: Option<u32>,
    connected: bool,
    last_report_ms: u64,
    now_ms: u64,
) -> bool {
    if exited || has_parent {
        return false;
    }
    match kind {
        SessionKind::Plugin => {
            if connected {
                return true;
            }
            match pid {
                Some(pid) => pid_alive(pid),
                None => now_ms.saturating_sub(last_report_ms) <= PLUGIN_STALE.as_millis() as u64,
            }
        }
        SessionKind::Hook => {
            if source == Source::Desktop {
                return true;
            }
            match pid {
                Some(pid) => pid_alive(pid),
                None => status.is_busy(),
            }
        }
    }
}

/// A live process that hosts plugin sessions as tabs, such as an OpenCode 2
/// TUI reporting through its CLI plugin part.
struct SessionHost<'a> {
    provider: &'a str,
    pid: u32,
    front: Option<&'a str>,
    tabs: HashSet<&'a str>,
    last_report_ms: u64,
}

/// Provider quiet sets, read from disk. The server reads them before listing,
/// outside the store lock, so an archive written since the last heartbeat is
/// already hidden.
pub fn read_quiet(ctx: &crate::paths::Context) -> BTreeMap<String, BTreeSet<String>> {
    let mut quiet = BTreeMap::new();
    for provider in providers::all() {
        let ids = provider.quiet_ids(ctx);
        if !ids.is_empty() {
            quiet.insert(provider.name().to_string(), ids);
        }
    }
    quiet
}

fn reporting_hosts(store: &Store) -> Vec<SessionHost<'_>> {
    store
        .snapshots
        .iter()
        .flat_map(|(provider, instances)| {
            instances
                .iter()
                .map(move |(instance, snapshot)| (provider, instance, snapshot))
        })
        .filter_map(|(provider, instance, snapshot)| {
            if snapshot.exited {
                return None;
            }
            let tabs = snapshot.tabs.as_ref()?;
            let pid = snapshot.pid?;
            if !store.is_connected(provider, instance) && !pid_alive(pid) {
                return None;
            }
            Some(SessionHost {
                provider: provider.as_str(),
                pid,
                front: snapshot.front.as_deref(),
                tabs: tabs.iter().map(String::as_str).collect(),
                last_report_ms: snapshot.last_report_ms,
            })
        })
        .collect()
}

/// Attach pane attribution from the hosting processes: the session's pane is
/// the one running a host that tabs it, preferring a host showing it in front.
fn attribute_host(
    provider: &str,
    session_id: &str,
    hosts: &[SessionHost<'_>],
) -> (Option<u32>, bool) {
    let mut best_front: Option<&SessionHost<'_>> = None;
    let mut best_any: Option<&SessionHost<'_>> = None;
    for host in hosts {
        if host.provider != provider || !host.tabs.contains(session_id) {
            continue;
        }
        if best_any.is_none_or(|best| host.last_report_ms > best.last_report_ms) {
            best_any = Some(host);
        }
        if host.front == Some(session_id)
            && best_front.is_none_or(|best| host.last_report_ms > best.last_report_ms)
        {
            best_front = Some(host);
        }
    }
    match best_front.or(best_any) {
        Some(host) => (Some(host.pid), host.front == Some(session_id)),
        None => (None, false),
    }
}

/// Stable short identifier for a session, derived only from its provider and
/// native session ID. It survives restarts and database rebuilds, so a session
/// keeps the same ID across `list`, `search`, and the TUI.
pub fn display_id(provider: &str, session_id: &str) -> String {
    // FNV-1a over the provider and session ID, so IDs do not depend on the
    // standard library's unspecified hasher.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in provider
        .bytes()
        .chain(std::iter::once(0))
        .chain(session_id.bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    // Crockford-style alphabet without look-alike letters (i, l, o, u).
    const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
    (0..6)
        .map(|_| {
            let digit = ALPHABET[(hash & 0x1f) as usize];
            hash >>= 5;
            digit as char
        })
        .collect()
}

impl ListedSession {
    /// Stable short ID shown in listings and accepted as a pattern by
    /// commands such as `attach`, `resume`, and `rm`.
    pub fn id(&self) -> String {
        display_id(&self.provider, &self.session_id)
    }

    /// The memo when set, otherwise the detected session title.
    pub fn display_title(&self) -> Option<&str> {
        self.memo.as_deref().or(self.title.as_deref())
    }

    /// Picker rows show the memo with the detected title appended, so fzf can
    /// still match the title it no longer displays on its own.
    pub fn picker_title(&self) -> String {
        match (self.memo.as_deref(), self.title.as_deref()) {
            (Some(memo), Some(title)) if memo != title => format!("{memo} ({title})"),
            (memo, title) => memo.or(title).unwrap_or("-").to_string(),
        }
    }

    pub fn is_active(&self, now_ms: u64) -> bool {
        is_session_active(
            self.exited,
            self.parent_id.is_some(),
            self.kind,
            self.source,
            self.status,
            self.pid,
            self.connected,
            self.last_report_ms,
            now_ms,
        )
    }

    pub fn process_attached(&self) -> bool {
        self.pid.is_some_and(pid_alive)
    }

    pub fn is_resumable(&self, store: &Store, now_ms: u64, idle: Option<Duration>) -> bool {
        if self.parent_id.is_some()
            || self.hidden
            || store.is_manual_removal(&self.provider, &self.session_id)
        {
            return false;
        }
        let tabbed = self.kind == SessionKind::Plugin
            && store
                .snapshots
                .get(&self.provider)
                .is_some_and(|instances| {
                    instances.values().any(|snapshot| snapshot.tabs.is_some())
                });
        // A tabbed agent's server can outlive its UI; only a live tab is attached.
        let attached = if tabbed {
            self.pane_pid.is_some_and(pid_alive)
        } else {
            !self.exited && self.process_attached()
        };
        if attached {
            return false;
        }
        if self.cwd.as_ref().is_none_or(|cwd| cwd.is_empty()) {
            return false;
        }
        if self.status.is_busy() {
            return true;
        }
        if !matches!(self.status, AgentStatus::Idle | AgentStatus::Done) {
            return false;
        }
        let Some(idle) = idle else {
            return false;
        };
        if self.source != Source::Cli || self.cmdline.is_empty() {
            return false;
        }
        idle_age_ms(self, store, now_ms) <= idle.as_millis() as u64
    }
}

/// Memos are single-line notes shown in delimited listings: collapse every
/// whitespace run, including tabs and newlines, to a single space.
pub fn normalize_memo(memo: &str) -> String {
    memo.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn created_or(created_ms: u64, fallback_ms: u64) -> u64 {
    if created_ms > 0 {
        created_ms
    } else {
        fallback_ms
    }
}

fn idle_age_ms(session: &ListedSession, store: &Store, now_ms: u64) -> u64 {
    let anchor = store.previous_heartbeat_ms.unwrap_or(now_ms);
    if session.last_report_ms > anchor {
        now_ms.saturating_sub(session.last_report_ms)
    } else {
        anchor.saturating_sub(session.last_report_ms)
    }
}

fn touch_session(session: &mut AgentSession, payload: &Value, provider: &str) {
    // Child hooks may carry the parent's transcript_path. Never show it as the
    // child's conversation; use the explicitly supplied child transcript instead.
    let keys: &[&str] = if session.parent_id.is_some() {
        &["agent_transcript_path", "agentTranscriptPath"]
    } else {
        &["transcript_path", "transcriptPath"]
    };
    if crate::transcript::supports(provider)
        && let Some(path) = string_field(payload, keys).filter(|path| !path.is_empty())
    {
        session.transcript_path = Some(path.to_string());
    }
    session.hooked = true;
    session.last_report_ms = now_ms();
    if let Some(delegator) = string_field(payload, &["delegator"]) {
        session.delegator = Some(delegator.to_string());
    }
    if let Some(cwd) = cwd_field(payload) {
        session.cwd = Some(cwd);
    }
    if let Some(title) = title_field(payload) {
        session.title = Some(title);
    }
    if let Some(pid) = u32_field(payload, &["pid"]) {
        session.pid = Some(pid);
    }
    if session.cmdline.is_empty()
        && let Some(sid) = crate::status::session_key(payload)
    {
        session.cmdline = providers::resume_cmd(provider, &sid);
    }
    let name = string_field(payload, &["hook_event_name", "hookEventName"]).unwrap_or("");
    session.exited = name.eq_ignore_ascii_case("SessionEnd");
}

fn string_list(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
