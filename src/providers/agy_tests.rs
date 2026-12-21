use std::collections::BTreeMap;

use serde_json::{Value, json};
use tempfile::tempdir;

use super::*;
use crate::status::{AgentStatus, Source};
use crate::transcript::{Entry, turns};

#[test]
fn hooks_json_install_preserves_user_named_hooks_and_uninstalls_cleanly() {
    let root = tempdir().unwrap();
    let bin = root.path().join("agent-berth");
    std::fs::write(&bin, []).unwrap();
    let ctx = Context::for_test(root.path(), &bin);
    let dest = Agy.hook_path(&ctx);
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    std::fs::write(
        &dest,
        serde_json::to_string_pretty(&json!({
            "lint-checker": {
                "PostToolUse": [{
                    "matcher": "run_command",
                    "hooks": [{"type": "command", "command": "./scripts/lint.sh", "timeout": 10}]
                }]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    Agy.install(&ctx).unwrap();
    let provider: &dyn Provider = &Agy;
    assert!(provider.hooks_installed(&ctx));
    assert!(!provider.hooks_outdated(&ctx));
    assert!(!provider.hooks_stale(&ctx));

    let installed: Value = serde_json::from_slice(&std::fs::read(&dest).unwrap()).unwrap();
    assert!(installed["lint-checker"].is_object());
    let ours = &installed["agent-berth"];
    for event in FLAT_HOOK_EVENTS {
        assert!(
            ours[event][0]["command"]
                .as_str()
                .unwrap()
                .contains("notify --provider agy")
        );
        assert!(ours[event][0].get("async").is_none());
    }
    for event in TOOL_HOOK_EVENTS {
        assert_eq!(ours[event][0]["matcher"], "*");
        assert!(
            ours[event][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains("notify --provider agy")
        );
    }

    Agy.uninstall(&ctx).unwrap();
    let remaining: Value = serde_json::from_slice(&std::fs::read(&dest).unwrap()).unwrap();
    assert!(remaining.get("agent-berth").is_none());
    assert!(remaining["lint-checker"].is_object());
}

#[test]
fn config_detection_checks_antigravity_cli_app_data_dir() {
    let root = tempdir().unwrap();
    let ctx = Context::for_test(root.path(), &root.path().join("agent-berth"));
    std::fs::create_dir_all(&ctx.gemini_dir).unwrap();
    assert!(!Agy.config_exists(&ctx));

    std::fs::create_dir_all(ctx.gemini_dir.join("antigravity-cli")).unwrap();
    assert!(Agy.config_exists(&ctx));
}

#[test]
fn lifecycle_tracks_turns_questions_and_background_work() {
    let mut sessions = BTreeMap::new();
    apply_hook(
        &mut sessions,
        &json!({
            "conversationId": "conv-1",
            "hookEventName": "SessionStart",
            "workspacePaths": ["/work/repo"]
        }),
    );
    assert!(sessions.is_empty());

    apply_hook(
        &mut sessions,
        &json!({
            "conversationId": "conv-1",
            "hookEventName": "PreInvocation",
            "invocationNum": 0,
            "lastUserInput": "<USER_REQUEST>\nFix failing\nunit test\n</USER_REQUEST>\n<ADDITIONAL_METADATA>now</ADDITIONAL_METADATA>",
            "transcriptPath": "/home/me/.gemini/antigravity-cli/brain/conv-1/.system_generated/logs/transcript.jsonl",
            "cwd": "/work/repo"
        }),
    );
    assert_eq!(sessions["conv-1"].status, AgentStatus::Running);
    assert_eq!(sessions["conv-1"].source, Source::Cli);
    assert_eq!(sessions["conv-1"].turns_started, 1);
    assert_eq!(
        sessions["conv-1"].title.as_deref(),
        Some("Fix failing unit test")
    );

    // Follow-up model call in the same turn does not double-count turns_started
    // or overwrite the initial prompt title.
    apply_hook(
        &mut sessions,
        &json!({
            "conversationId": "conv-1",
            "hookEventName": "PreInvocation",
            "invocationNum": 1,
            "lastUserInput": "Later prompt"
        }),
    );
    assert_eq!(sessions["conv-1"].turns_started, 1);
    assert_eq!(
        sessions["conv-1"].title.as_deref(),
        Some("Fix failing unit test")
    );

    apply_hook(
        &mut sessions,
        &json!({
            "conversationId": "conv-1",
            "hookEventName": "PreToolUse",
            "toolCall": {"id": "call_1", "name": "ask_question", "args": {}}
        }),
    );
    assert_eq!(sessions["conv-1"].status, AgentStatus::Waiting);

    apply_hook(
        &mut sessions,
        &json!({
            "conversationId": "conv-1",
            "hookEventName": "PostToolUse",
            "toolCall": {"id": "call_1", "name": "ask_question", "args": {}}
        }),
    );
    assert_eq!(sessions["conv-1"].status, AgentStatus::Running);

    // Stop while background tasks are still active keeps the session running.
    apply_hook(
        &mut sessions,
        &json!({
            "conversationId": "conv-1",
            "hookEventName": "Stop",
            "fullyIdle": false
        }),
    );
    assert_eq!(sessions["conv-1"].status, AgentStatus::Running);
    assert_eq!(sessions["conv-1"].turns_ended, 0);

    apply_hook(
        &mut sessions,
        &json!({
            "conversationId": "conv-1",
            "hookEventName": "Stop",
            "fullyIdle": true,
            "terminationReason": "NO_TOOL_CALL"
        }),
    );
    assert_eq!(sessions["conv-1"].status, AgentStatus::Done);
    assert_eq!(sessions["conv-1"].turns_ended, 1);
}

#[test]
fn detects_desktop_surface_from_transcript_path() {
    let mut sessions = BTreeMap::new();
    apply_hook(
        &mut sessions,
        &json!({
            "conversationId": "app-conv",
            "hookEventName": "PreInvocation",
            "transcriptPath": "/Users/me/.gemini/antigravity/brain/app-conv/.system_generated/logs/transcript.jsonl"
        }),
    );
    assert_eq!(sessions["app-conv"].source, Source::Desktop);
}

#[test]
fn parses_full_and_compact_agy_transcripts_into_turns() {
    let rows = [
        json!({
            "step_index": 0,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "content": "<USER_REQUEST>\nRun cargo test\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\n2026-12-21\n</ADDITIONAL_METADATA>"
        }),
        json!({
            "step_index": 1,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "thinking": "Checking test suite.\n",
            "content": "Running tests now.",
            "tool_calls": [{
                "name": "run_command",
                "args": {"CommandLine": "\"cargo test\"", "WaitMsBeforeAsync": "5000"}
            }]
        }),
        json!({
            "step_index": 2,
            "source": "MODEL",
            "type": "GENERIC",
            "status": "DONE",
            "content": "Created At: 2026-12-21T12:00:00Z\nCompleted At: 2026-12-21T12:00:01Z\ntest result: ok. 12 passed"
        }),
        json!({
            "step_index": 3,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "content": "All 12 tests passed."
        }),
    ];
    let parsed = turns(rows.iter().filter_map(|row| Agy.parse(row)));
    assert_eq!(parsed.len(), 1);
    assert!(parsed[0].complete);
    assert_eq!(parsed[0].reply().as_deref(), Some("All 12 tests passed."));

    let entries: Vec<&Entry> = parsed[0].entries().collect();
    assert_eq!(
        entries,
        vec![
            &Entry::Prompt {
                text: "Run cargo test".into()
            },
            &Entry::Thinking {
                text: "Checking test suite.".into()
            },
            &Entry::Text {
                text: "Running tests now.".into()
            },
            &Entry::ToolCall {
                name: "run_command".into(),
                input: json!({"CommandLine": "cargo test", "WaitMsBeforeAsync": 5000}).to_string(),
            },
            &Entry::ToolResult {
                text: "test result: ok. 12 passed".into()
            },
            &Entry::Text {
                text: "All 12 tests passed.".into()
            },
        ]
    );
}

#[test]
fn locates_brain_session_log_and_prefers_full_transcript() {
    let root = tempdir().unwrap();
    let logs = root
        .path()
        .join("conv-abc")
        .join(".system_generated")
        .join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    let compact = logs.join(COMPACT_LOG);
    let full = logs.join(FULL_LOG);
    let row = json!({"step_index": 0, "type": "USER_INPUT", "content": "hi"}).to_string() + "\n";
    std::fs::write(&compact, &row).unwrap();
    assert!(Agy.is_session_log(&compact, "conv-abc"));
    assert!(!Agy.is_session_log(&compact, "other"));

    std::fs::write(&full, &row).unwrap();
    assert!(Agy.is_session_log(&full, "conv-abc"));
    assert!(!Agy.is_session_log(&compact, "conv-abc"));
}
