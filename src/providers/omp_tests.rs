use super::*;
use serde_json::json;
use tempfile::tempdir;

use crate::paths::Context as AppContext;
use crate::transcript::{self, Conversation, Entry, Source, turns};

#[test]
fn install_writes_extension_and_uninstall_removes_it() {
    let dir = tempdir().unwrap();
    let ctx = AppContext::for_test(dir.path(), &dir.path().join("bin/agent-berth"));
    assert!(!Omp.config_exists(&ctx));

    std::fs::create_dir_all(&ctx.omp_dir).unwrap();
    assert!(Omp.config_exists(&ctx));

    let dest = Omp.install(&ctx).unwrap();
    assert_eq!(dest, ctx.omp_dir.join("extensions/agent-berth.ts"));
    let source = std::fs::read_to_string(&dest).unwrap();
    assert!(source.contains("node:net"));
    assert!(source.contains("provider: \"omp\""));
    assert!((&Omp as &dyn Provider).hooks_installed(&ctx));
    assert!(!(&Omp as &dyn Provider).hooks_stale(&ctx));
    assert!(!Omp.outdated(&ctx));

    std::fs::write(&dest, "export default function () {}\n").unwrap();
    assert!(Omp.outdated(&ctx));

    Omp.install(&ctx).unwrap();
    assert!(!Omp.outdated(&ctx));

    Omp.uninstall(&ctx).unwrap();
    assert!(!dest.exists());
    Omp.uninstall(&ctx).unwrap();
}

#[test]
fn skill_block_titles_normalize_to_slash_commands() {
    assert_eq!(
        Omp.normalize_title(
            "<skill name=\"review-code\" location=\"/skills/review-code/SKILL.md\"># Review</skill>"
        ),
        "/review-code"
    );
    assert_eq!(
        Omp.normalize_title(
            "<skill name=\"review-code\" location=\"/s/SKILL.md\">\nbody\n</skill> src/lib.rs"
        ),
        "/review-code src/lib.rs"
    );
    assert_eq!(Omp.normalize_title("Fix the parser"), "Fix the parser");
    assert_eq!(
        Omp.normalize_title("<skill name=\"x\">no location</skill>"),
        "<skill name=\"x\">no location</skill>"
    );
    assert_eq!(
        Omp.normalize_title("<skill name=\"\" location=\"/s\">body</skill>"),
        "<skill name=\"\" location=\"/s\">body</skill>"
    );
}

#[test]
fn locates_transcript_past_first_line_title_slot() {
    let dir = tempdir().unwrap();
    let ctx = AppContext::for_test(dir.path(), &dir.path().join("bin/agent-berth"));
    let sessions = Omp.root(&ctx).join("--tmp-work--");
    std::fs::create_dir_all(&sessions).unwrap();
    let path = sessions.join("2026-12-21T12-00-00_s1.jsonl");
    let rows = [
        json!({
            "type": "title",
            "v": 1,
            "title": "Fix parser",
            "source": "auto",
            "updatedAt": "2026-12-21T12:00:00Z",
            "pad": "                        "
        }),
        json!({
            "type": "session",
            "version": 3,
            "id": "s1",
            "timestamp": "2026-12-21T12:00:00Z",
            "cwd": "/tmp/work"
        }),
        json!({
            "type": "message",
            "id": "m1",
            "parentId": null,
            "message": {"role": "user", "content": "Fix it"}
        }),
        json!({
            "type": "message",
            "id": "m2",
            "parentId": "m1",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "Fixed."}],
                "stopReason": "stop"
            }
        }),
    ];
    let body: String = rows.iter().map(|row| format!("{row}\n")).collect();
    std::fs::write(&path, body).unwrap();

    let found = transcript::full(&Source {
        provider: "omp".into(),
        session_id: "s1".into(),
        path: None,
        root: Some(Omp.root(&ctx)),
    })
    .unwrap();
    let Conversation::Turns(parsed_turns) = found else {
        panic!("expected structured turns");
    };
    assert_eq!(parsed_turns.len(), 1);
    assert!(parsed_turns[0].complete);
    assert_eq!(parsed_turns[0].reply().as_deref(), Some("Fixed."));

    let missing = transcript::full(&Source {
        provider: "omp".into(),
        session_id: "other".into(),
        path: None,
        root: Some(Omp.root(&ctx)),
    });
    assert!(missing.is_err());
}

#[test]
fn parses_messages_synthetic_context_thinking_tools_and_turn_boundaries() {
    let rows = [
        json!({"type": "title", "v": 1, "title": "Slot", "updatedAt": "t", "pad": ""}),
        json!({"type": "session", "version": 3, "id": "s1"}),
        json!({"type": "message", "id": "u1", "message": {
            "role": "user",
            "content": [{"type": "text", "text": "Run tests"}]
        }}),
        json!({"type": "message", "id": "u2", "message": {
            "role": "user",
            "synthetic": true,
            "content": [{"type": "text", "text": "<system-reminder>rules</system-reminder>"}]
        }}),
        json!({"type": "message", "id": "a1", "message": {
            "role": "assistant",
            "content": [
                {"type": "thinking", "thinking": "checking suite"},
                {"type": "text", "text": "Running cargo test"},
                {"type": "toolCall", "id": "c1", "name": "bash", "arguments": {"command": "cargo test"}}
            ],
            "stopReason": "toolUse"
        }}),
        json!({"type": "message", "id": "t1", "message": {
            "role": "toolResult",
            "toolCallId": "c1",
            "toolName": "bash",
            "content": [{"type": "text", "text": "ok"}]
        }}),
        json!({"type": "model_usage", "id": "mu1", "purpose": "title"}),
        json!({"type": "title_change", "id": "tc1", "title": "Run tests", "source": "auto"}),
        json!({"type": "message", "id": "a2", "message": {
            "role": "assistant",
            "content": [{"type": "text", "text": "All tests pass."}],
            "stopReason": "stop"
        }}),
    ];
    let parsed: Vec<_> = rows.iter().filter_map(|row| Omp.parse(row)).collect();
    assert_eq!(parsed.len(), 5);
    assert!(parsed[0].starts_turn);
    assert!(!parsed[0].ends_turn);
    assert!(!parsed[1].starts_turn);
    assert_eq!(
        parsed[1].entries,
        vec![Entry::Context {
            text: "<system-reminder>rules</system-reminder>".into()
        }]
    );
    assert!(!parsed[2].ends_turn);
    assert_eq!(
        parsed[2].entries,
        vec![
            Entry::Thinking {
                text: "checking suite".into()
            },
            Entry::Text {
                text: "Running cargo test".into()
            },
            Entry::ToolCall {
                name: "bash".into(),
                input: "{\"command\":\"cargo test\"}".into(),
            },
        ]
    );
    assert_eq!(
        parsed[3].entries,
        vec![Entry::ToolResult { text: "ok".into() }]
    );
    assert!(parsed[4].ends_turn);

    let grouped = turns(parsed);
    assert_eq!(grouped.len(), 1);
    assert!(grouped[0].complete);
    assert_eq!(grouped[0].reply().as_deref(), Some("All tests pass."));

    for stop_reason in ["stop", "aborted", "error"] {
        let record = Omp
            .parse(&json!({
                "type": "message",
                "id": "end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Stopped"}],
                    "stopReason": stop_reason
                }
            }))
            .unwrap();
        assert!(record.ends_turn, "{stop_reason}");
    }
    for stop_reason in ["toolUse", "length"] {
        let record = Omp
            .parse(&json!({
                "type": "message",
                "id": "mid",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Continuing"}],
                    "stopReason": stop_reason
                }
            }))
            .unwrap();
        assert!(!record.ends_turn, "{stop_reason}");
    }
    assert_eq!(
        Omp.record_id(&json!({"type": "message", "id": "m42"})),
        Some("m42")
    );
}
