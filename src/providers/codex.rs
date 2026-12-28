use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use anyhow::Result;
use serde_json::{Value, json};

use super::{
    Discovery, Focus, HookEvents, Integration, Messaging, Provider, Transcript, TranscriptLog,
    command_handler, focus_or_desktop, group_is_ours, load_object, log_preview, log_transcript,
    run_send_cmd, save_object,
};
use crate::hubs::{Hub, Preview};
use crate::paths::Context;
use crate::status::{
    AgentEvent, AgentEventKind, AgentSession, Source, apply_event, session_key, string_field,
    u32_field,
};
use crate::store::ListedSession;
use crate::transcript::{
    Conversation, Entry, Record, content, context, first_text, prompt, said, thinking, tool_result,
};

/// User messages that Codex adds itself: the environment, instruction files,
/// skill bodies, and the history it hands a reviewer.
const INJECTED_PREFIXES: &[&str] = &[
    "<environment_context>",
    "<user_instructions>",
    "<skill>",
    "# AGENTS.md instructions",
    "The following is the Codex agent history",
];

const HOOK_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "Stop",
    "Interrupt",
    "SubagentStop",
    "SessionEnd",
];

const AUTO_REVIEW_CHUNK_BYTES: usize = 64 * 1024;
const AUTO_REVIEW_MAX_TAIL_BYTES: u64 = 64 * 1024 * 1024;

pub struct Codex;

impl Provider for Codex {
    fn name(&self) -> &'static str {
        "codex"
    }

    fn logo(&self) -> &'static str {
        "⌘"
    }

    fn resume_cmd(&self, session_id: &str) -> Vec<String> {
        vec!["codex".into(), "resume".into(), session_id.into()]
    }

    fn hooks(&self) -> Option<&dyn HookEvents> {
        Some(self)
    }

    fn discovery(&self) -> Option<&dyn Discovery> {
        Some(self)
    }

    fn log(&self) -> Option<&dyn TranscriptLog> {
        Some(self)
    }
}

impl HookEvents for Codex {
    fn apply_hook(&self, sessions: &mut BTreeMap<String, AgentSession>, event: &Value) {
        apply_hook(sessions, event);
    }

    fn enrich(&self, payload: &mut Value) {
        if !payload.is_object() {
            return;
        }
        enrich_originator(
            payload,
            std::env::var("CODEX_INTERNAL_ORIGINATOR_OVERRIDE")
                .ok()
                .as_deref(),
        );
        enrich_auto_review(payload);
        if u32_field(payload, &["pid"])
            .filter(|&pid| pid != 0)
            .is_none()
            && let Some(pid) = crate::process::ancestor_named("codex")
        {
            payload["pid"] = pid.into();
        }
    }
}

fn enrich_originator(payload: &mut Value, originator: Option<&str>) {
    // Capture this in the hook process: the long-lived berth server has a
    // different environment, and rollout metadata predates client switches.
    if string_field(payload, &["originator"]).is_none() {
        payload["originator"] = originator
            .filter(|value| !value.is_empty())
            .unwrap_or("codex-cli")
            .into();
    }
}

fn enrich_auto_review(payload: &mut Value) {
    if string_field(payload, &["hook_event_name", "hookEventName"]) != Some("PermissionRequest") {
        return;
    }
    if string_field(payload, &["approvals_reviewer"]).is_some() {
        return;
    }
    if uses_auto_review(payload) {
        payload["approvals_reviewer"] = Value::String("auto_review".into());
    }
}

impl Discovery for Codex {
    fn discover(&self, ctx: &Context, sessions: &mut BTreeMap<String, AgentSession>) -> bool {
        discover(ctx, sessions)
    }
}

impl Focus for Codex {
    fn focus(&self, ctx: &Context, hub: &dyn Hub, session: &ListedSession) -> Result<()> {
        focus_or_desktop(ctx, hub, session, || {
            super::open_desktop_url(&desktop_url(&session.session_id)?)
        })
    }
}

impl Messaging for Codex {
    // `codex queue` hands the message to the shared local app-server that the
    // interactive session is attached to.
    fn send(&self, _hub: &dyn Hub, session: &ListedSession, message: &str) -> Result<()> {
        run_send_cmd(
            session,
            &[
                "codex".into(),
                "queue".into(),
                "--thread".into(),
                session.session_id.clone(),
                "--message".into(),
                message.into(),
            ],
        )
    }
}

impl Transcript for Codex {
    fn transcript(
        &self,
        ctx: &Context,
        hub: &dyn Hub,
        session: &ListedSession,
    ) -> Result<Conversation> {
        log_transcript(self, ctx, hub, session)
    }

    fn preview(&self, ctx: &Context, hub: &dyn Hub, session: &ListedSession) -> Option<Preview> {
        log_preview(self, ctx, hub, session)
    }
}

impl TranscriptLog for Codex {
    fn root(&self, ctx: &Context) -> PathBuf {
        ctx.codex_home.join("sessions")
    }

    fn is_session_file(&self, file_name: &str, session_id: &str) -> bool {
        file_name.starts_with("rollout-") && file_name.ends_with(&format!("-{session_id}.jsonl"))
    }

    fn is_session_record(&self, row: &Value, session_id: &str) -> bool {
        row["type"] == "session_meta"
            && row["payload"]["id"]
                .as_str()
                .or_else(|| row["payload"]["session_id"].as_str())
                == Some(session_id)
    }

    fn parse(&self, row: &Value) -> Option<Record> {
        let item = &row["payload"];
        let marker = |starts_turn, ends_turn| Record {
            entries: Vec::new(),
            starts_turn,
            ends_turn,
        };
        match row["type"].as_str()? {
            "event_msg" => match item["type"].as_str()? {
                "task_started" => Some(marker(true, false)),
                "task_complete" | "turn_aborted" => Some(marker(false, true)),
                _ => None,
            },
            "response_item" => {
                let entries = match item["type"].as_str()? {
                    "message" => match item["role"].as_str()? {
                        "user" => {
                            let text = first_text(&item["content"]);
                            let injected = INJECTED_PREFIXES
                                .iter()
                                .any(|prefix| text.starts_with(prefix));
                            content(&item["content"], if injected { context } else { prompt })
                        }
                        "assistant" => content(&item["content"], said),
                        _ => return None,
                    },
                    "function_call" | "custom_tool_call" => vec![Entry::ToolCall {
                        name: item["name"].as_str().unwrap_or("call").to_string(),
                        input: item["arguments"]
                            .as_str()
                            .or_else(|| item["input"].as_str())
                            .unwrap_or("")
                            .to_string(),
                    }],
                    "function_call_output" | "custom_tool_call_output" => {
                        tool_result(&item["output"])
                    }
                    "reasoning" => thinking(item).into_iter().collect(),
                    _ => return None,
                };
                let starts_turn = entries
                    .iter()
                    .any(|entry| matches!(entry, Entry::Prompt { .. }));
                Some(Record {
                    entries,
                    starts_turn,
                    ends_turn: false,
                })
            }
            _ => None,
        }
    }
}

fn apply_hook(sessions: &mut BTreeMap<String, AgentSession>, event: &Value) {
    let Some(sid) = session_key(event) else {
        return;
    };
    let Some(name) = string_field(event, &["hook_event_name", "hookEventName"]) else {
        return;
    };
    let kind = match name {
        "SessionStart" => Some(AgentEventKind::SessionStart),
        "UserPromptSubmit" => Some(AgentEventKind::PromptSubmit),
        "PreToolUse" => Some(AgentEventKind::ToolStart),
        "PostToolUse" => Some(AgentEventKind::ToolComplete),
        "SessionEnd" => Some(AgentEventKind::SessionEnd),
        "PermissionRequest" => Some(
            if string_field(event, &["approvals_reviewer"]) == Some("auto_review") {
                AgentEventKind::PermissionReview
            } else {
                AgentEventKind::PermissionRequest
            },
        ),
        "Stop" | "Interrupt" => Some(AgentEventKind::Stop),
        "SubagentStop" => {
            if string_field(event, &["agent_id", "agentId"]).is_none() {
                return;
            }
            Some(AgentEventKind::SessionEnd)
        }
        _ => None,
    };
    let Some(kind) = kind else {
        return;
    };
    let parent_id = string_field(event, &["agent_id", "agentId"]).map(|_| {
        string_field(event, &["session_id", "sessionId"])
            .unwrap_or("")
            .to_string()
    });
    let existing = sessions
        .get(&sid)
        .or_else(|| parent_id.as_ref().and_then(|id| sessions.get(id)));
    let source = source_for(event, existing);
    apply_event(
        sessions,
        AgentEvent {
            session_id: sid,
            kind,
            source,
            pid: u32_field(event, &["pid"]),
            parent_id,
            background_running: false,
        },
    );
}

fn uses_auto_review(event: &Value) -> bool {
    let (Some(path), Some(turn_id)) = (
        string_field(event, &["transcript_path"]),
        string_field(event, &["turn_id"]),
    ) else {
        return false;
    };
    uses_auto_review_in_file(Path::new(path), turn_id, AUTO_REVIEW_MAX_TAIL_BYTES)
}

fn uses_auto_review_in_file(path: &Path, turn_id: &str, max_tail_bytes: u64) -> bool {
    // Check before opening so a pipe, FIFO, or device cannot block the hook.
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    // PermissionRequest also fires for automatic reviews. The hook omits the
    // reviewer, but Codex records it in the active turn's transcript context.
    // Scan backwards from the tail in bounded chunks so large rollout logs are
    // never read from byte 0; multi-chunk lines are queued as chunks and joined
    // once at their opening newline to stay linear in bytes scanned.
    let len = meta.len();
    let floor = len.saturating_sub(max_tail_bytes);
    let mut pos = len;
    let mut partial_chunks: Vec<Vec<u8>> = Vec::new();
    while pos > floor {
        let start = pos
            .saturating_sub(AUTO_REVIEW_CHUNK_BYTES as u64)
            .max(floor);
        let to_read = (pos - start) as usize;
        if file.seek(SeekFrom::Start(start)).is_err() {
            return false;
        }
        let mut buf = vec![0u8; to_read];
        let mut read_len = 0;
        while read_len < to_read {
            match file.read(&mut buf[read_len..]) {
                Ok(0) => break,
                Ok(n) => read_len += n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
        buf.truncate(read_len);

        let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
            if start > 0 {
                partial_chunks.push(buf);
                pos = start;
                continue;
            }
            if let Some(decision) = check_reassembled_line(&buf, &mut partial_chunks, turn_id) {
                return decision;
            }
            break;
        };

        if let Some(decision) =
            check_reassembled_line(&buf[last_nl + 1..], &mut partial_chunks, turn_id)
        {
            return decision;
        }

        if start > 0 {
            let first_nl = buf.iter().position(|&b| b == b'\n').unwrap();
            if first_nl < last_nl {
                for raw_line in buf[first_nl + 1..last_nl].rsplit(|&b| b == b'\n') {
                    if let Some(decision) = check_turn_context_line(raw_line, turn_id) {
                        return decision;
                    }
                }
            }
            partial_chunks.push(buf[..first_nl].to_vec());
        } else {
            for raw_line in buf[..last_nl].rsplit(|&b| b == b'\n') {
                if let Some(decision) = check_turn_context_line(raw_line, turn_id) {
                    return decision;
                }
            }
        }
        pos = start;
    }
    false
}

fn check_reassembled_line(
    prefix: &[u8],
    partial_chunks: &mut Vec<Vec<u8>>,
    turn_id: &str,
) -> Option<bool> {
    if partial_chunks.is_empty() {
        return check_turn_context_line(prefix, turn_id);
    }
    let total = prefix.len() + partial_chunks.iter().map(Vec::len).sum::<usize>();
    let mut line = Vec::with_capacity(total);
    line.extend_from_slice(prefix);
    for chunk in partial_chunks.drain(..).rev() {
        line.extend_from_slice(&chunk);
    }
    check_turn_context_line(&line, turn_id)
}

fn check_turn_context_line(raw_line: &[u8], turn_id: &str) -> Option<bool> {
    if raw_line.is_empty() {
        return None;
    }
    let line = std::str::from_utf8(raw_line).ok()?;
    if !line.contains("\"turn_context\"") {
        return None;
    }
    let row = serde_json::from_str::<Value>(line).ok()?;
    if row.get("type").and_then(Value::as_str) != Some("turn_context") {
        return None;
    }
    let context = row.get("payload")?;
    if string_field(context, &["turn_id"]) == Some(turn_id) {
        return Some(string_field(context, &["approvals_reviewer"]) == Some("auto_review"));
    }
    None
}

fn source_for(event: &Value, existing: Option<&AgentSession>) -> Source {
    if let Some(origin) = string_field(event, &["originator"]) {
        return Source::from_label(origin);
    }
    existing.map(|session| session.source).unwrap_or_default()
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn desktop_url(session_id: &str) -> Result<String> {
    anyhow::ensure!(is_uuid(session_id), "invalid Codex desktop session ID");
    Ok(format!("codex://threads/{session_id}"))
}

struct SessionIndexCache {
    mtime: SystemTime,
    len: u64,
    titles: HashMap<String, String>,
}

static SESSION_INDEX_CACHE: OnceLock<Mutex<HashMap<PathBuf, SessionIndexCache>>> = OnceLock::new();

type RolloutIdCache = HashMap<PathBuf, (SystemTime, u64, Option<String>)>;

static ROLLOUT_ID_CACHE: OnceLock<Mutex<RolloutIdCache>> = OnceLock::new();

fn with_session_index(path: &Path, f: impl FnOnce(&HashMap<String, String>)) {
    let cache = SESSION_INDEX_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(_) => {
            if let Ok(mut guard) = cache.lock() {
                guard.remove(path);
            }
            return;
        }
    };
    let mtime = meta.modified().ok();
    let len = meta.len();
    if let Some(mtime) = mtime
        && let Ok(guard) = cache.lock()
        && let Some(entry) = guard.get(path)
        && entry.mtime == mtime
        && entry.len == len
    {
        f(&entry.titles);
        return;
    }
    let Ok(index) = std::fs::read_to_string(path) else {
        return;
    };
    let mut titles = HashMap::new();
    // The index is append-only; the last valid name for each session wins.
    for line in index.lines().rev() {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let (Some(id), Some(title)) = (
            string_field(&row, &["id"]),
            string_field(&row, &["thread_name"]),
        ) else {
            continue;
        };
        titles
            .entry(id.to_string())
            .or_insert_with(|| title.to_string());
    }
    f(&titles);
    if let Some(mtime) = mtime
        && let Ok(mut guard) = cache.lock()
    {
        guard.insert(path.to_path_buf(), SessionIndexCache { mtime, len, titles });
    }
}

pub(crate) fn needs_title_refresh(
    ctx: &Context,
    sessions: &BTreeMap<String, AgentSession>,
) -> bool {
    if sessions.is_empty() {
        return false;
    }
    let mut needs = false;
    with_session_index(&ctx.codex_home.join("session_index.jsonl"), |titles| {
        needs = sessions.iter().any(|(id, session)| {
            titles
                .get(id)
                .is_some_and(|title| session.title.as_deref() != Some(title.as_str()))
        });
    });
    needs
}

pub(crate) fn refresh_titles(ctx: &Context, sessions: &mut BTreeMap<String, AgentSession>) -> bool {
    if sessions.is_empty() {
        return false;
    }
    let mut changed = false;
    with_session_index(&ctx.codex_home.join("session_index.jsonl"), |titles| {
        for (id, session) in sessions.iter_mut() {
            if let Some(title) = titles.get(id)
                && session.title.as_deref() != Some(title.as_str())
            {
                session.title = Some(title.clone());
                changed = true;
            }
        }
    });
    changed
}

fn discover(ctx: &Context, sessions: &mut BTreeMap<String, AgentSession>) -> bool {
    let mut changed = drop_archived(ctx, sessions);
    changed |= refresh_titles(ctx, sessions);
    changed
}

fn drop_archived(ctx: &Context, sessions: &mut BTreeMap<String, AgentSession>) -> bool {
    if sessions.is_empty() {
        return false;
    }
    let archived = session_ids_in(&ctx.codex_home.join("archived_sessions"));
    let has_desktop = sessions.values().any(|s| s.source == Source::Desktop);
    let known = if has_desktop {
        let mut ids = session_ids_in(&ctx.codex_home.join("sessions"));
        ids.extend(archived.iter().cloned());
        ids
    } else {
        HashSet::new()
    };
    let before = sessions.len();
    sessions.retain(|sid, session| {
        if archived.contains(sid) {
            return false;
        }
        session.source != Source::Desktop || known.contains(sid)
    });
    sessions.len() != before
}

fn session_ids_in(root: &Path) -> HashSet<String> {
    let mut ids = HashSet::new();
    collect_session_ids(root, &mut ids);
    ids
}

fn collect_session_ids(root: &Path, ids: &mut HashSet<String>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_session_ids(&path, ids);
            continue;
        }
        if let Some(id) = session_id_from_rollout(&path) {
            ids.insert(id);
        }
    }
}

fn rollout_filename_session_id(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    if stem.len() > 36
        && stem.as_bytes()[stem.len() - 37] == b'-'
        && is_uuid(&stem[stem.len() - 36..])
    {
        return Some(stem[stem.len() - 36..].to_string());
    }
    None
}

fn session_id_from_rollout(path: &Path) -> Option<String> {
    if let Some(id) = rollout_filename_session_id(path) {
        return Some(id);
    }
    let meta = std::fs::metadata(path).ok();
    let key = meta
        .as_ref()
        .and_then(|m| m.modified().ok().map(|mtime| (mtime, m.len())));
    let cache = ROLLOUT_ID_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((mtime, len)) = key
        && let Ok(guard) = cache.lock()
        && let Some((cached_mtime, cached_len, cached_id)) = guard.get(path)
        && *cached_mtime == mtime
        && *cached_len == len
    {
        return cached_id.clone();
    }
    let parsed = parse_rollout_session_id(path);
    if let Some((mtime, len)) = key
        && let Ok(mut guard) = cache.lock()
    {
        guard.insert(path.to_path_buf(), (mtime, len, parsed.clone()));
    }
    parsed
}

fn parse_rollout_session_id(path: &Path) -> Option<String> {
    let line = std::fs::File::open(path)
        .ok()
        .and_then(|file| BufReader::new(file).lines().next())
        .and_then(Result::ok);
    if let Some(line) = line
        && let Ok(data) = serde_json::from_str::<Value>(&line)
    {
        let payload = if data.get("type").and_then(Value::as_str) == Some("session_meta") {
            data.get("payload").cloned().unwrap_or(data)
        } else {
            data
        };
        if let Some(id) = string_field(&payload, &["session_id", "id"]) {
            return Some(id.to_string());
        }
    }
    let stem = path.file_stem()?.to_str()?;
    let parts: Vec<_> = stem.split('-').collect();
    if parts.len() >= 5 {
        return Some(parts[parts.len() - 5..].join("-"));
    }
    None
}

impl Integration for Codex {
    fn install(&self, ctx: &Context) -> Result<PathBuf> {
        let dest = self.hook_path(ctx);
        let mut data = load_object(&dest)?;
        plan(ctx, &mut data);
        save_object(&dest, &data)?;
        Ok(dest)
    }

    fn uninstall(&self, ctx: &Context) -> Result<()> {
        let dest = self.hook_path(ctx);
        if !dest.exists() {
            return Ok(());
        }
        let mut data = load_object(&dest)?;
        let Some(hooks) = data.get_mut("hooks").and_then(Value::as_object_mut) else {
            return Ok(());
        };
        let events: Vec<String> = hooks.keys().cloned().collect();
        for event in events {
            let Some(groups) = hooks.get_mut(&event).and_then(Value::as_array_mut) else {
                continue;
            };
            groups.retain(|group| !group_is_ours(group, self.name()));
            if groups.is_empty() {
                hooks.remove(&event);
            }
        }
        if hooks.is_empty() {
            data.as_object_mut().unwrap().remove("hooks");
        }
        save_object(&dest, &data)?;
        Ok(())
    }

    fn hook_path(&self, ctx: &Context) -> PathBuf {
        ctx.codex_home.join("hooks.json")
    }

    fn outdated(&self, ctx: &Context) -> bool {
        let Ok(current) = load_object(&self.hook_path(ctx)) else {
            return false;
        };
        let mut planned = current.clone();
        plan(ctx, &mut planned);
        planned != current
    }

    fn config_exists(&self, ctx: &Context) -> bool {
        ctx.codex_home.is_dir()
    }
}

fn plan(ctx: &Context, data: &mut Value) {
    if !data.is_object() {
        *data = json!({});
    }
    let hooks = data
        .as_object_mut()
        .unwrap()
        .entry("hooks")
        .or_insert_with(|| json!({}));
    if !hooks.is_object() {
        *hooks = json!({});
    }
    // Codex ignores async hooks in `exec` mode, so install synchronous hooks.
    let handler = command_handler(ctx, Codex.name(), 3, false);
    for event in HOOK_EVENTS {
        let groups = hooks
            .as_object_mut()
            .unwrap()
            .entry(*event)
            .or_insert_with(|| json!([]));
        let mut kept = Vec::new();
        if let Some(items) = groups.as_array() {
            kept.extend(
                items
                    .iter()
                    .filter(|group| !group_is_ours(group, Codex.name()))
                    .cloned(),
            );
        }
        let group = json!({"hooks": [handler.clone()]});
        kept.push(group);
        *groups = Value::Array(kept);
    }
}

#[cfg(test)]
#[path = "codex_tests.rs"]
mod tests;
