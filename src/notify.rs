use std::io;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::ipc;
use crate::paths::{Context as AppContext, DELEGATOR_ENV};
use crate::providers;

const MAX_HOOK_TEXT_BYTES: usize = 64 * 1024;

const HOOK_ALLOWED_KEYS: &[&str] = &[
    "hook_event_name",
    "hookEventName",
    "session_id",
    "sessionId",
    "conversationId",
    "conversation_id",
    "agent_id",
    "agentId",
    "parentConversationId",
    "parent_conversation_id",
    "subagentType",
    "subagent_type",
    "turn_id",
    "approvals_reviewer",
    "pid",
    "delegator",
    "originator",
    "source",
    "entrypoint",
    "cwd",
    "workdir",
    "workDir",
    "working_directory",
    "work_dir",
    "directory",
    "workspacePaths",
    "title",
    "name",
    "thread_name",
    "session_name",
    "conversation_title",
    "display_name",
    "lastUserInput",
    "last_user_input",
    "transcript_path",
    "transcriptPath",
    "agent_transcript_path",
    "agentTranscriptPath",
    "artifactDirectoryPath",
    "artifact_directory_path",
    "notification_type",
    "notificationType",
    "invocationNum",
    "fullyIdle",
    "tool_name",
    "toolName",
    "toolCall",
    "background_tasks",
];

pub fn run(ctx: &AppContext, provider: String) -> Result<()> {
    let payload: Value = serde_json::from_reader(io::stdin().lock())
        .context("notify payload must be a JSON object on stdin")?;
    let reply = providers::lookup(&provider)
        .and_then(|p| p.hooks())
        .and_then(|hooks| hooks.hook_output());
    send_payload(ctx, provider, payload)?;
    if let Some(reply) = reply {
        println!("{reply}");
    }
    Ok(())
}

pub fn send_payload(ctx: &AppContext, provider: String, mut payload: Value) -> Result<()> {
    enrich_delegator(&mut payload, std::env::var(DELEGATOR_ENV).ok().as_deref());
    if let Some(hooks) = providers::lookup(&provider).and_then(|p| p.hooks()) {
        hooks.enrich(&mut payload);
    }
    trim_hook_payload(&mut payload);
    match ipc::notify(ctx, provider, payload) {
        Ok(()) => Ok(()),
        Err(_) => Ok(()),
    }
}

/// Drops bulky hook fields the server never reads (such as `tool_response` and
/// `tool_input`) so large file reads or tool outputs never exceed the server's
/// IPC frame limit. Non-hook plugin snapshots are left untouched.
fn trim_hook_payload(payload: &mut Value) {
    let Some(obj) = payload.as_object_mut() else {
        return;
    };
    if !obj.contains_key("hook_event_name") && !obj.contains_key("hookEventName") {
        return;
    }
    obj.retain(|key, _| HOOK_ALLOWED_KEYS.contains(&key.as_str()));

    if let Some(Value::Object(call)) = obj.get_mut("toolCall") {
        call.retain(|key, _| key == "name");
    }
    if let Some(Value::Array(tasks)) = obj.get_mut("background_tasks") {
        for task in tasks.iter_mut() {
            if let Some(task_obj) = task.as_object_mut() {
                task_obj.retain(|key, _| matches!(key.as_str(), "waitingFor" | "status" | "state"));
            }
        }
    }
    for key in ["lastUserInput", "last_user_input"] {
        if let Some(Value::String(text)) = obj.get_mut(key)
            && text.len() > MAX_HOOK_TEXT_BYTES
        {
            let mut end = MAX_HOOK_TEXT_BYTES;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
        }
    }
}

/// Hooks and plugins run inside the agent's process tree, which inherited the
/// window environment `new` set, so this process sees the delegator the
/// long-lived server cannot.
fn enrich_delegator(payload: &mut Value, delegator: Option<&str>) {
    if let Some(id) = delegator.filter(|id| !id.is_empty())
        && payload.is_object()
        && payload.get("delegator").is_none()
    {
        payload["delegator"] = Value::String(id.to_string());
    }
}

#[cfg(test)]
#[path = "notify_tests.rs"]
mod tests;
