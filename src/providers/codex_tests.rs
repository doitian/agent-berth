use super::*;
use crate::paths::Context as AppContext;
use crate::status::AgentStatus;
use tempfile::tempdir;

#[test]
fn desktop_focus_links_to_the_session_and_rejects_invalid_ids() {
    let id = "01a0b525-b641-7472-90cf-14dba7db3162";
    assert_eq!(
        desktop_url(id).unwrap(),
        "codex://threads/01a0b525-b641-7472-90cf-14dba7db3162"
    );
    for invalid in [
        "",
        "new",
        "../settings",
        "01a0b525-b641-7472-90cf-14dba7db3162?prompt=hello",
        "01a0b525-b641-7472-90cf-14dba7db3162&command",
        "01a0b525-b641-7472-90cf-14dba7db316g",
        "01a0b525/b641-7472-90cf-14dba7db3162",
    ] {
        assert!(desktop_url(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn hooks_preserve_known_source_and_children_inherit_the_parent_source() {
    let mut sessions = BTreeMap::new();
    for (originator, expected) in [
        ("Codex Desktop", Source::Desktop),
        ("codex_work_desktop", Source::Desktop),
        ("codex-tui", Source::Cli),
        ("codex_exec", Source::Cli),
    ] {
        apply_hook(
            &mut sessions,
            &json!({
                "session_id":"s", "hook_event_name":"UserPromptSubmit",
                "originator":originator
            }),
        );
        assert_eq!(sessions["s"].source, expected);
        apply_hook(
            &mut sessions,
            &json!({"session_id":"s", "hook_event_name":"PreToolUse"}),
        );
        assert_eq!(sessions["s"].source, expected);
        apply_hook(
            &mut sessions,
            &json!({"session_id":"s", "agent_id":"child", "hook_event_name":"PreToolUse"}),
        );
        assert_eq!(sessions["s:child"].source, expected);
        apply_hook(
            &mut sessions,
            &json!({"session_id":"s", "agent_id":"child", "hook_event_name":"SubagentStop"}),
        );
    }
}

#[test]
fn automatic_approval_review_does_not_wait_for_user_input() {
    let root = tempdir().unwrap();
    let transcript = root.path().join("rollout.jsonl");
    std::fs::write(
        &transcript,
        format!(
            "{}\n",
            json!({"type":"turn_context","payload":{
                "turn_id":"turn", "approvals_reviewer":"auto_review"
            }})
        ),
    )
    .unwrap();
    let mut sessions = BTreeMap::new();
    for event_name in ["UserPromptSubmit", "PreToolUse", "PermissionRequest"] {
        let mut event = json!({
            "session_id":"s", "hook_event_name":event_name,
            "turn_id":"turn", "transcript_path":transcript
        });
        enrich_auto_review(&mut event);
        apply_hook(&mut sessions, &event);
        assert_eq!(sessions["s"].status, AgentStatus::Running, "{event_name}");
    }
}

#[test]
fn apply_hook_does_not_read_transcript_on_server() {
    let root = tempdir().unwrap();
    let transcript = root.path().join("rollout.jsonl");
    std::fs::write(
        &transcript,
        "{\"type\":\"turn_context\",\"payload\":{\"turn_id\":\"turn\",\"approvals_reviewer\":\"auto_review\"}}\n",
    )
    .unwrap();
    let mut sessions = BTreeMap::new();
    apply_hook(
        &mut sessions,
        &json!({
            "session_id":"s", "hook_event_name":"PermissionRequest",
            "turn_id":"turn", "transcript_path":transcript
        }),
    );
    assert_eq!(sessions["s"].status, AgentStatus::Waiting);
}

#[test]
fn automatic_approval_review_recovers_a_persisted_waiting_session() {
    let root = tempdir().unwrap();
    let transcript = root.path().join("rollout.jsonl");
    std::fs::write(
        &transcript,
        "{\"type\":\"turn_context\",\"payload\":{\"turn_id\":\"turn\",\"approvals_reviewer\":\"auto_review\"}}\n",
    )
    .unwrap();
    let mut sessions: BTreeMap<String, AgentSession> = serde_json::from_value(json!({
        "s": {"status":"waiting", "background_only":true, "title":"Keep this title"}
    }))
    .unwrap();
    let mut event = json!({
        "session_id":"s", "hook_event_name":"PermissionRequest",
        "turn_id":"turn", "transcript_path":transcript
    });
    enrich_auto_review(&mut event);
    apply_hook(&mut sessions, &event);
    assert_eq!(sessions["s"].status, AgentStatus::Running);
    assert!(!sessions["s"].background_only);
    assert_eq!(sessions["s"].title.as_deref(), Some("Keep this title"));
}

#[test]
fn permission_requests_wait_unless_active_turn_confirms_auto_review() {
    let root = tempdir().unwrap();
    let transcript = root.path().join("rollout.jsonl");
    for contexts in [
        vec![],
        vec![json!({"turn_id":"turn", "approvals_reviewer":"user"})],
        vec![json!({"turn_id":"other", "approvals_reviewer":"auto_review"})],
        vec![json!({"turn_id":"turn"})],
        vec![json!({"turn_id":"turn", "approvals_reviewer":"unknown"})],
        vec![
            json!({"turn_id":"turn", "approvals_reviewer":"auto_review"}),
            json!({"turn_id":"turn", "approvals_reviewer":"user"}),
        ],
    ] {
        let text: String = contexts
            .iter()
            .map(|context| format!("{}\n", json!({"type":"turn_context","payload":context})))
            .collect();
        std::fs::write(&transcript, text).unwrap();
        let mut sessions = BTreeMap::new();
        let mut event = json!({
            "session_id":"s", "hook_event_name":"PermissionRequest",
            "turn_id":"turn", "transcript_path":transcript
        });
        enrich_auto_review(&mut event);
        apply_hook(&mut sessions, &event);
        assert_eq!(sessions["s"].status, AgentStatus::Waiting, "{contexts:?}");
    }
}

#[test]
fn unavailable_approval_context_preserves_permission_waiting() {
    let root = tempdir().unwrap();
    let transcript = root.path().join("missing.jsonl");
    let mut event = json!({
        "session_id":"s", "hook_event_name":"PermissionRequest",
        "turn_id":"turn", "transcript_path":transcript
    });
    for contents in [
        None,
        Some("not json\n{\"type\":\"turn_context\",\"payload\":"),
    ] {
        if let Some(contents) = contents {
            std::fs::write(&transcript, contents).unwrap();
        }
        let mut sessions = BTreeMap::new();
        let mut enriched = event.clone();
        enrich_auto_review(&mut enriched);
        apply_hook(&mut sessions, &enriched);
        assert_eq!(sessions["s"].status, AgentStatus::Waiting);
    }
    std::fs::write(
        &transcript,
        "{\"type\":\"turn_context\",\"payload\":{\"turn_id\":\"turn\",\"approvals_reviewer\":\"auto_review\"}}\n",
    )
    .unwrap();
    event.as_object_mut().unwrap().remove("turn_id");
    let mut sessions = BTreeMap::new();
    enrich_auto_review(&mut event);
    apply_hook(&mut sessions, &event);
    assert_eq!(sessions["s"].status, AgentStatus::Waiting);
}

#[test]
fn auto_review_reads_long_turns_over_1mib_and_handles_chunk_boundaries() {
    use std::io::Write;
    let root = tempdir().unwrap();
    let transcript = root.path().join("large-rollout.jsonl");
    let filler = format!(
        "{{\"type\":\"event_msg\",\"payload\":\"{}\"}}\n",
        "x".repeat(1000)
    );
    let long_turn = "{\"type\":\"turn_context\",\"payload\":{\"turn_id\":\"turn-long\",\"approvals_reviewer\":\"auto_review\"}}\n";
    let straddling = "{\"type\":\"turn_context\",\"payload\":{\"turn_id\":\"turn-boundary\",\"approvals_reviewer\":\"auto_review\"}}\n";
    let early = "{\"type\":\"turn_context\",\"payload\":{\"turn_id\":\"turn-early\",\"approvals_reviewer\":\"auto_review\"}}\n";
    // A single line spanning multiple 64 KiB chunks tests linear reassembly.
    let huge_line = format!(
        "{{\"type\":\"response_item\",\"payload\":\"{}\"}}\n",
        "y".repeat(AUTO_REVIEW_CHUNK_BYTES * 3 + 500)
    );

    let mut file = std::fs::File::create(&transcript).unwrap();
    file.write_all(early.as_bytes()).unwrap();
    for _ in 0..400 {
        file.write_all(filler.as_bytes()).unwrap();
    }
    file.write_all(long_turn.as_bytes()).unwrap();
    // Write > 2 MiB of tool output (including a multi-chunk line) after `turn-long`.
    file.write_all(huge_line.as_bytes()).unwrap();
    let after_long_lines = (2 * 1024 * 1024 / filler.len()) + 50;
    for _ in 0..after_long_lines {
        file.write_all(filler.as_bytes()).unwrap();
    }
    // Place `straddling` right across a 64 KiB chunk boundary from EOF.
    file.write_all(straddling.as_bytes()).unwrap();
    let mut tail_len = 0usize;
    while tail_len + filler.len() < AUTO_REVIEW_CHUNK_BYTES - 10 {
        file.write_all(filler.as_bytes()).unwrap();
        tail_len += filler.len();
    }
    drop(file);

    assert!(uses_auto_review(&json!({
        "hook_event_name":"PermissionRequest",
        "turn_id":"turn-boundary",
        "transcript_path":transcript
    })));
    assert!(uses_auto_review(&json!({
        "hook_event_name":"PermissionRequest",
        "turn_id":"turn-long",
        "transcript_path":transcript
    })));
    // Verify the cap bounds reads on pathological files without writing 64 MiB.
    assert!(!uses_auto_review_in_file(
        &transcript,
        "turn-early",
        512 * 1024
    ));
}

#[cfg(unix)]
#[test]
fn auto_review_skips_fifo_and_directory_without_blocking() {
    let root = tempdir().unwrap();
    assert!(!uses_auto_review(&json!({
        "hook_event_name":"PermissionRequest",
        "turn_id":"turn",
        "transcript_path":root.path()
    })));

    let fifo = root.path().join("pipe.jsonl");
    let c_path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
    assert!(!uses_auto_review(&json!({
        "hook_event_name":"PermissionRequest",
        "turn_id":"turn",
        "transcript_path":fifo
    })));
}

#[test]
fn discovers_latest_index_title_without_changing_activity() {
    let root = tempdir().unwrap();
    let ctx = AppContext::for_test(root.path(), &root.path().join("agent-berth"));
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    std::fs::write(
        ctx.codex_home.join("session_index.jsonl"),
        concat!(
            "{\"id\":\"s\",\"thread_name\":\"Original title\"}\n",
            "invalid json\n",
            "{\"id\":\"untracked\",\"thread_name\":\"Other session\"}\n",
            "{\"id\":\"s\",\"thread_name\":\"Renamed session\"}\n",
            "{\"id\":\"s\",\"thread_name\":42}\n",
            "{\"id\":\"s\",\"thread_name\":\"\"}\n",
            "{\"id\":\"s\",\"thread_name\":",
        ),
    )
    .unwrap();
    let mut sessions = BTreeMap::from([(
        "s".into(),
        AgentSession {
            status: AgentStatus::Done,
            last_report_ms: 123,
            ..AgentSession::default()
        },
    )]);

    assert!(discover(&ctx, &mut sessions));
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions["s"].title.as_deref(), Some("Renamed session"));
    assert_eq!(sessions["s"].status, AgentStatus::Done);
    assert_eq!(sessions["s"].last_report_ms, 123);
    assert!(!discover(&ctx, &mut sessions));
}

#[test]
fn missing_index_preserves_hook_title() {
    let root = tempdir().unwrap();
    let ctx = AppContext::for_test(root.path(), &root.path().join("agent-berth"));
    let mut sessions = BTreeMap::from([(
        "s".into(),
        AgentSession {
            title: Some("Hook title".into()),
            ..AgentSession::default()
        },
    )]);

    assert!(!discover(&ctx, &mut sessions));
    assert_eq!(sessions["s"].title.as_deref(), Some("Hook title"));
}

#[test]
fn drops_sessions_moved_to_archived_sessions() {
    let root = tempdir().unwrap();
    let ctx = AppContext::for_test(root.path(), &root.path().join("agent-berth"));
    let dir = ctx.codex_home.join("archived_sessions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("rollout-2026-09-20T17-50-44-01a0be39-a601-7e20-bcb1-60122ec3c8c6.jsonl"),
        "{\"type\":\"session_meta\",\"payload\":{\"session_id\":\"01a0be39-a601-7e20-bcb1-60122ec3c8c6\"}}\n",
    )
    .unwrap();
    let mut sessions = BTreeMap::new();
    sessions.insert(
        "01a0be39-a601-7e20-bcb1-60122ec3c8c6".into(),
        AgentSession::default(),
    );
    sessions.insert("keep".into(), AgentSession::default());
    assert!(drop_archived(&ctx, &mut sessions));
    assert!(sessions.contains_key("keep"));
    assert!(!sessions.contains_key("01a0be39-a601-7e20-bcb1-60122ec3c8c6"));
}

#[test]
fn extracts_uuid_from_rollout_filename_without_parsing_contents() {
    let root = tempdir().unwrap();
    let uuid = "01a0be39-a601-7e20-bcb1-60122ec3c8c6";
    let path = root
        .path()
        .join(format!("rollout-2026-09-20T17-50-44-{uuid}.jsonl"));
    // Unparsable content proves the filename UUID short-circuits file I/O.
    std::fs::write(&path, "not valid json").unwrap();
    assert_eq!(session_id_from_rollout(&path).as_deref(), Some(uuid));

    let non_uuid = root.path().join("rollout-custom.jsonl");
    std::fs::write(
        &non_uuid,
        "{\"type\":\"session_meta\",\"payload\":{\"session_id\":\"custom-sid\"}}\n",
    )
    .unwrap();
    assert_eq!(
        session_id_from_rollout(&non_uuid).as_deref(),
        Some("custom-sid")
    );
}

#[test]
fn drops_desktop_sessions_without_session_files() {
    let root = tempdir().unwrap();
    let ctx = AppContext::for_test(root.path(), &root.path().join("agent-berth"));
    let mut sessions = BTreeMap::new();
    sessions.insert(
        "test-desktop".into(),
        AgentSession {
            source: Source::Desktop,
            status: AgentStatus::Running,
            ..AgentSession::default()
        },
    );
    sessions.insert(
        "cli-keep".into(),
        AgentSession {
            source: Source::Cli,
            status: AgentStatus::Running,
            ..AgentSession::default()
        },
    );
    assert!(drop_archived(&ctx, &mut sessions));
    assert!(sessions.contains_key("cli-keep"));
    assert!(!sessions.contains_key("test-desktop"));
}

#[test]
fn codex_originator_comes_from_the_hook_environment_unless_explicit() {
    for (environment, expected) in [
        (Some("Codex Desktop"), "Codex Desktop"),
        (Some("codex_work_desktop"), "codex_work_desktop"),
        (Some("codex-tui"), "codex-tui"),
        (None, "codex-cli"),
        (Some(""), "codex-cli"),
    ] {
        let mut payload = serde_json::json!({});
        enrich_originator(&mut payload, environment);
        assert_eq!(payload["originator"], expected);
        let mut payload = serde_json::json!({"originator":"explicit"});
        enrich_originator(&mut payload, environment);
        assert_eq!(payload["originator"], "explicit");
    }
}

#[test]
fn transcript_turns_follow_task_markers_and_hide_injected_context() {
    let rows = [
        json!({"type":"session_meta","payload":{"id":"s"}}),
        json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}),
        json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>cwd</environment_context>"}]}}),
        json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"$ship-it"}]}}),
        json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<skill><name>ship-it</name></skill>"}]}}),
        json!({"type":"response_item","payload":{"type":"function_call","name":"exec","arguments":"{\"cmd\":\"ls\"}"}}),
        json!({"type":"event_msg","payload":{"type":"token_count"}}),
        json!({"type":"response_item","payload":{"type":"function_call_output","output":"src"}}),
        json!({"type":"response_item","payload":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Shipped."}]}}),
        json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"t1","last_agent_message":"Shipped."}}),
        json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"t2"}}),
        json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"again"}]}}),
    ];
    let turns = crate::transcript::turns(rows.iter().filter_map(|row| Codex.parse(row)));
    assert_eq!(turns.len(), 2);
    assert!(turns[0].complete && !turns[1].complete);
    let first: Vec<_> = turns[0].entries().collect();
    assert!(matches!(first[0], Entry::Context { .. }));
    assert!(matches!(first[1], Entry::Prompt { text } if text == "$ship-it"));
    assert!(matches!(first[2], Entry::Context { .. }));
    assert!(matches!(first.last(), Some(Entry::Text { text }) if text == "Shipped."));
}
