use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Map, Value, json};

use super::{
    Focus, HookEvents, Integration, Messaging, Provider, Transcript, TranscriptLog,
    command_handler, handler_is_ours, load_object, or_hub_transcript, save_object,
};
use crate::hubs::{Hub, Preview};
use crate::paths::Context;
use crate::status::{
    AgentEvent, AgentEventKind, AgentSession, Source, apply_event, session_key, string_field,
    u32_field,
};
use crate::store::ListedSession;
use crate::transcript::{self, Conversation, Entry, Record};

const HOOK_GROUP: &str = "agent-berth";
const FLAT_HOOK_EVENTS: &[&str] = &["SessionStart", "PreInvocation", "Stop"];
const TOOL_HOOK_EVENTS: &[&str] = &["PreToolUse", "PostToolUse"];
const COMPACT_LOG: &str = "transcript.jsonl";
const FULL_LOG: &str = "transcript_full.jsonl";
const QUESTION_TOOLS: &[&str] = &["ask_question"];

pub struct Agy;

impl Provider for Agy {
    fn name(&self) -> &'static str {
        "agy"
    }

    fn logo(&self) -> &'static str {
        "▲"
    }

    fn resume_cmd(&self, session_id: &str) -> Vec<String> {
        vec!["agy".into(), "--resume".into(), session_id.into()]
    }

    fn session_env(&self) -> Option<&'static str> {
        Some("ANTIGRAVITY_CONVERSATION_ID")
    }

    fn hooks(&self) -> Option<&dyn HookEvents> {
        Some(self)
    }

    fn log(&self) -> Option<&dyn TranscriptLog> {
        Some(self)
    }
}

impl HookEvents for Agy {
    fn apply_hook(&self, sessions: &mut BTreeMap<String, AgentSession>, event: &Value) {
        apply_hook(sessions, event);
    }

    fn enrich(&self, payload: &mut Value) {
        if !payload.is_object() {
            return;
        }
        if u32_field(payload, &["pid"])
            .filter(|&pid| pid != 0)
            .is_none()
            && let Some(pid) = crate::process::ancestor_named("agy")
        {
            payload["pid"] = pid.into();
        }
        if let Ok(root) = std::env::var("ANTIGRAVITY_ROOT_CONVERSATION_ID")
            && !root.is_empty()
            && string_field(payload, &["parentConversationId", "parent_conversation_id"]).is_none()
            && session_key(payload).as_deref() != Some(root.as_str())
        {
            payload["parentConversationId"] = Value::String(root);
        }
    }

    /// Antigravity parses hook stdout strictly as protojson and logs an error
    /// on empty output.
    fn hook_output(&self) -> Option<&'static str> {
        Some("{}")
    }
}

fn apply_hook(sessions: &mut BTreeMap<String, AgentSession>, event: &Value) {
    let Some(sid) = session_key(event) else {
        return;
    };
    let Some(name) = string_field(event, &["hookEventName", "hook_event_name"]) else {
        return;
    };
    let kind = match name {
        "SessionStart" => Some(AgentEventKind::SessionStart),
        "PreInvocation" => Some(if invocation_num(event) == 0 {
            AgentEventKind::PromptSubmit
        } else {
            AgentEventKind::ToolStart
        }),
        "PreToolUse" => Some(if is_question_tool(event) {
            AgentEventKind::QuestionAsked
        } else {
            AgentEventKind::ToolStart
        }),
        "PostToolUse" | "PostInvocation" => Some(AgentEventKind::ToolComplete),
        "PermissionRequest" => Some(AgentEventKind::PermissionRequest),
        "Stop" => Some(AgentEventKind::Stop),
        "SessionEnd" => Some(AgentEventKind::SessionEnd),
        _ => None,
    };
    let Some(kind) = kind else {
        return;
    };
    let background_running = kind == AgentEventKind::Stop
        && event.get("fullyIdle").and_then(Value::as_bool) == Some(false);
    let parent_id = string_field(event, &["parentConversationId", "parent_conversation_id"])
        .filter(|parent| *parent != sid)
        .map(str::to_string);
    apply_event(
        sessions,
        AgentEvent {
            session_id: sid.clone(),
            kind,
            source: source_for(event),
            pid: u32_field(event, &["pid"]),
            parent_id,
            background_running,
        },
    );
    if let Some(session) = sessions.get_mut(&sid)
        && session.title.is_none()
        && let Some(input) = string_field(event, &["lastUserInput", "last_user_input"])
    {
        let cleaned = collapse_whitespace(&extract_user_request(input));
        if !cleaned.is_empty() {
            session.title = Some(cleaned);
        }
    }
}

fn invocation_num(event: &Value) -> u64 {
    event
        .get("invocationNum")
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

fn is_question_tool(event: &Value) -> bool {
    event
        .get("toolCall")
        .and_then(|call| string_field(call, &["name"]))
        .or_else(|| string_field(event, &["tool_name", "toolName"]))
        .is_some_and(|tool| QUESTION_TOOLS.contains(&tool))
}

fn source_for(event: &Value) -> Source {
    if let Some(label) = string_field(event, &["source", "entrypoint"]) {
        return Source::from_label(label);
    }
    for key in [
        "transcriptPath",
        "transcript_path",
        "artifactDirectoryPath",
        "artifact_directory_path",
    ] {
        if let Some(path) = string_field(event, &[key]) {
            let normalized = path.replace('\\', "/");
            if normalized
                .split('/')
                .any(|part| matches!(part, "antigravity" | "antigravity-ide"))
            {
                return Source::Desktop;
            }
            if normalized.split('/').any(|part| part == "antigravity-cli") {
                return Source::Cli;
            }
        }
    }
    Source::Cli
}

impl Focus for Agy {}

impl Messaging for Agy {
    fn send(&self, hub: &dyn Hub, session: &ListedSession, message: &str) -> Result<()> {
        if session.source != Source::Desktop || hub.hosts(session) {
            return hub.send(session, message);
        }
        anyhow::bail!(
            "{} {} runs in Antigravity Desktop/IDE, which takes no message from here",
            session.provider,
            session.session_id
        )
    }
}

impl Transcript for Agy {
    fn transcript(
        &self,
        ctx: &Context,
        hub: &dyn Hub,
        session: &ListedSession,
    ) -> Result<Conversation> {
        or_hub_transcript(
            transcript::full(&agy_log_source(ctx, session)),
            hub,
            session,
        )
    }

    fn preview(&self, ctx: &Context, hub: &dyn Hub, session: &ListedSession) -> Option<Preview> {
        hub.preview(ctx, session)
            .or_else(|| Some(Preview::Log(agy_log_source(ctx, session))))
    }
}

/// Prefer `transcript_full.jsonl` beside the compact `transcript.jsonl` that
/// hooks report, since the compact file truncates long outputs.
fn agy_log_source(ctx: &Context, session: &ListedSession) -> transcript::Source {
    let path = session.transcript_path.as_deref().map(|reported| {
        let reported_path = Path::new(reported);
        if reported_path.file_name() == Some(OsStr::new(COMPACT_LOG)) {
            let full = reported_path.with_file_name(FULL_LOG);
            if full.is_file() {
                return full.display().to_string();
            }
        }
        reported.to_string()
    });
    transcript::Source {
        provider: session.provider.clone(),
        session_id: session.session_id.clone(),
        path,
        root: Some(Agy.root(ctx)),
    }
}

impl TranscriptLog for Agy {
    fn root(&self, ctx: &Context) -> PathBuf {
        ctx.gemini_dir.join("antigravity-cli").join("brain")
    }

    fn is_session_file(&self, file_name: &str, _session_id: &str) -> bool {
        matches!(file_name, FULL_LOG | COMPACT_LOG)
    }

    /// Logs live under `brain/<conversation-id>/.system_generated/logs/`.
    /// Prefer `transcript_full.jsonl` when both exist in the same folder.
    fn is_session_log(&self, path: &Path, session_id: &str) -> bool {
        let Some(name) = path.file_name().and_then(OsStr::to_str) else {
            return false;
        };
        if !matches!(name, FULL_LOG | COMPACT_LOG) {
            return false;
        }
        if name == COMPACT_LOG && path.with_file_name(FULL_LOG).is_file() {
            return false;
        }
        path.parent()
            .filter(|logs| logs.file_name() == Some(OsStr::new("logs")))
            .and_then(Path::parent)
            .filter(|sys| sys.file_name() == Some(OsStr::new(".system_generated")))
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .is_some_and(|dir| dir == OsStr::new(session_id))
    }

    fn is_session_record(&self, row: &Value, session_id: &str) -> bool {
        if let Some(cid) = string_field(row, &["conversationId", "conversation_id"]) {
            return cid == session_id;
        }
        row.get("step_index").is_some_and(Value::is_u64)
            && row.get("type").is_some_and(Value::is_string)
    }

    fn parse(&self, row: &Value) -> Option<Record> {
        let step_type = row.get("type").and_then(Value::as_str)?;
        let source = row.get("source").and_then(Value::as_str).unwrap_or("");
        let status = row.get("status").and_then(Value::as_str).unwrap_or("");
        let content = row.get("content").and_then(Value::as_str).unwrap_or("");
        let error = row.get("error").and_then(Value::as_str).unwrap_or("");

        match step_type {
            "USER_INPUT" => {
                let text = extract_user_request(content);
                if text.is_empty() {
                    return None;
                }
                let synthetic = source == "USER_IMPLICIT";
                Some(Record {
                    entries: vec![if synthetic {
                        Entry::Context { text }
                    } else {
                        Entry::Prompt { text }
                    }],
                    starts_turn: !synthetic,
                    ends_turn: false,
                })
            }
            "PLANNER_RESPONSE" => {
                let mut entries = Vec::new();
                if let Some(thinking) = row
                    .get("thinking")
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty())
                {
                    entries.push(Entry::Thinking {
                        text: thinking.trim().to_string(),
                    });
                }
                if !content.is_empty() {
                    entries.push(Entry::Text {
                        text: content.to_string(),
                    });
                }
                let calls = row
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let mut has_calls = false;
                for call in calls {
                    let Some(name) = call
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                    else {
                        continue;
                    };
                    has_calls = true;
                    entries.push(Entry::ToolCall {
                        name: name.to_string(),
                        input: decode_tool_args(call.get("args")),
                    });
                }
                let failed = matches!(status, "ERROR" | "INVALID" | "CANCELED" | "INTERRUPTED");
                if failed && entries.is_empty() && !error.is_empty() {
                    entries.push(Entry::Text {
                        text: error.to_string(),
                    });
                }
                let ends_turn = failed || (status == "DONE" && !has_calls);
                if entries.is_empty() && !ends_turn {
                    return None;
                }
                Some(Record {
                    entries,
                    starts_turn: false,
                    ends_turn,
                })
            }
            "ERROR_MESSAGE" => {
                let text = if !error.is_empty() { error } else { content };
                Some(Record {
                    entries: (!text.is_empty())
                        .then(|| Entry::Text {
                            text: text.to_string(),
                        })
                        .into_iter()
                        .collect(),
                    starts_turn: false,
                    ends_turn: true,
                })
            }
            "CHECKPOINT" | "EPHEMERAL_MESSAGE" => None,
            _ if source == "MODEL" => {
                let stripped = strip_tool_header(content);
                let text = if !stripped.is_empty() {
                    stripped
                } else {
                    error
                };
                (!text.is_empty()).then(|| Record {
                    entries: vec![Entry::ToolResult {
                        text: text.to_string(),
                    }],
                    ..Record::default()
                })
            }
            _ => {
                let text = if !content.is_empty() { content } else { error };
                (!text.is_empty()).then(|| Record {
                    entries: vec![Entry::Context {
                        text: text.to_string(),
                    }],
                    ..Record::default()
                })
            }
        }
    }
}

/// Extracts `<USER_REQUEST>...</USER_REQUEST>` blocks so metadata tags
/// (`<ADDITIONAL_METADATA>`, `<USER_SETTINGS_CHANGE>`) stay out of prompts and
/// titles. Plain strings without tags pass through unchanged.
fn extract_user_request(content: &str) -> String {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    let mut parts = Vec::new();
    let mut rest = content;
    while let Some(start) = rest.find(OPEN) {
        let after_open = &rest[start + OPEN.len()..];
        let Some(end) = after_open.find(CLOSE) else {
            break;
        };
        let body = after_open[..end]
            .strip_prefix('\n')
            .unwrap_or(&after_open[..end]);
        let body = body.strip_suffix('\n').unwrap_or(body);
        if !body.is_empty() {
            parts.push(body);
        }
        rest = &after_open[end + CLOSE.len()..];
    }
    if parts.is_empty() {
        content.trim().to_string()
    } else {
        parts.join("\n\n")
    }
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `transcript.jsonl` (compact) re-encodes each argument value as a JSON
/// string, while `transcript_full.jsonl` keeps native JSON values. Normalize
/// compact string-encoded JSON values when every entry in `args` is a string
/// that parses as JSON, without touching genuine JSON strings in full logs.
fn decode_tool_args(args: Option<&Value>) -> String {
    let Some(Value::Object(map)) = args else {
        return args.map(Value::to_string).unwrap_or_else(|| "{}".into());
    };
    if map.is_empty() {
        return "{}".into();
    }
    let all_encoded = map.values().all(|val| {
        val.as_str()
            .is_some_and(|raw| serde_json::from_str::<Value>(raw).is_ok())
    });
    if !all_encoded {
        return Value::Object(map.clone()).to_string();
    }
    let mut decoded = Map::with_capacity(map.len());
    for (key, val) in map {
        let parsed = val
            .as_str()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .unwrap_or_else(|| val.clone());
        decoded.insert(key.clone(), parsed);
    }
    Value::Object(decoded).to_string()
}

/// Antigravity prefixes tool step outputs with `Step Id` / `Created At` /
/// `Completed At` bookkeeping lines before the tool's own output.
fn strip_tool_header(content: &str) -> &str {
    let mut rest = content;
    if let Some(after) = rest
        .strip_prefix("Step Id: ")
        .and_then(|tail| tail.split_once('\n'))
    {
        rest = after.1;
    }
    let Some(after_created) = rest
        .strip_prefix("Created At: ")
        .and_then(|tail| tail.split_once('\n'))
    else {
        return content;
    };
    rest = after_created.1;
    if let Some(after_completed) = rest
        .strip_prefix("Completed At: ")
        .and_then(|tail| tail.split_once('\n'))
    {
        rest = after_completed.1;
    }
    rest
}

impl Integration for Agy {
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
        let Some(root) = data.as_object_mut() else {
            return Ok(());
        };
        root.retain(|name, spec| name != HOOK_GROUP && !spec_is_ours(spec));
        save_object(&dest, &data)?;
        Ok(())
    }

    fn hook_path(&self, ctx: &Context) -> PathBuf {
        ctx.gemini_dir.join("config").join("hooks.json")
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
        ctx.gemini_dir.join("antigravity-cli").is_dir()
    }
}

fn plan(ctx: &Context, data: &mut Value) {
    if !data.is_object() {
        *data = json!({});
    }
    let handler = command_handler(ctx, Agy.name(), 5, false);
    let mut spec = Map::new();
    for event in FLAT_HOOK_EVENTS {
        spec.insert((*event).into(), json!([handler.clone()]));
    }
    for event in TOOL_HOOK_EVENTS {
        spec.insert(
            (*event).into(),
            json!([{"matcher": "*", "hooks": [handler.clone()]}]),
        );
    }
    let root = data.as_object_mut().unwrap();
    root.retain(|name, existing| name == HOOK_GROUP || !spec_is_ours(existing));
    root.insert(HOOK_GROUP.into(), Value::Object(spec));
}

fn spec_is_ours(spec: &Value) -> bool {
    let Some(events) = spec.as_object() else {
        return false;
    };
    events.values().any(|items| {
        items.as_array().is_some_and(|list| {
            list.iter().any(|entry| {
                handler_is_ours(entry, Agy.name())
                    || entry
                        .get("hooks")
                        .and_then(Value::as_array)
                        .is_some_and(|hooks| {
                            hooks
                                .iter()
                                .any(|handler| handler_is_ours(handler, Agy.name()))
                        })
            })
        })
    })
}

#[cfg(test)]
#[path = "agy_tests.rs"]
mod tests;
