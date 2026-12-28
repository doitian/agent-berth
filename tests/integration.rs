mod support;

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::mock_llm::MockLlm;
use support::{Agent, Sandbox, success};

/// Locate an agent client on PATH, honoring Windows shim extensions such as
/// the `.cmd` wrappers npm installs for JavaScript clients.
fn client_executable(name: &str, path: &OsStr) -> Option<PathBuf> {
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .map(|ext| ext.trim().to_ascii_lowercase())
            .filter(|ext| !ext.is_empty())
            .collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(path).find_map(|dir| {
        extensions.iter().find_map(|ext| {
            let candidate = dir.join(format!("{name}{ext}"));
            candidate.is_file().then_some(candidate)
        })
    })
}

/// Drop the sandbox's fake client binary and search the real PATH after it,
/// so setup can read `opencode --version` from the installed client.
fn reveal_real_client(sandbox: &mut Sandbox, provider: &str, original_path: &OsStr) {
    let fixture = sandbox
        .root
        .path()
        .join("bin")
        .join(format!("{provider}{}", std::env::consts::EXE_SUFFIX));
    let _ = fs::remove_file(fixture);
    let mut paths = vec![sandbox.root.path().join("bin")];
    paths.extend(std::env::split_paths(original_path));
    sandbox
        .env
        .insert("PATH".into(), std::env::join_paths(paths).unwrap());
}

fn client_command(sandbox: &Sandbox, executable: &Path) -> std::process::Command {
    #[cfg(windows)]
    if executable
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
    {
        let mut command = sandbox.command("cmd.exe");
        command.arg("/c").arg(executable);
        return command;
    }
    sandbox.command(executable)
}

#[test]
fn agy_hooks_emit_json_response_and_report_lifecycle_and_transcript() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let pid = std::process::id();
    let logs_dir = sandbox
        .root
        .path()
        .join("gemini/antigravity-cli/brain/conv-42/.system_generated/logs");
    fs::create_dir_all(&logs_dir).unwrap();
    let compact = logs_dir.join("transcript.jsonl");
    let full = logs_dir.join("transcript_full.jsonl");
    fs::write(
        &compact,
        format!(
            "{}\n",
            json!({"step_index": 0, "type": "USER_INPUT", "content": "truncated"})
        ),
    )
    .unwrap();
    fs::write(
        &full,
        format!(
            "{}\n{}\n{}\n{}\n",
            json!({
                "step_index": 0,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": "DONE",
                "content": "<USER_REQUEST>\nFix parser bug\n</USER_REQUEST>"
            }),
            json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{"name": "run_command", "args": {"CommandLine": "cargo test"}}]
            }),
            json!({
                "step_index": 2,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "content": "Created At: 2026-12-21T00:00:00Z\nCompleted At: 2026-12-21T00:00:01Z\nok"
            }),
            json!({
                "step_index": 3,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "content": "Parser bug is fixed."
            }),
        ),
    )
    .unwrap();

    let send = |payload: Value| -> String {
        let mut child = sandbox
            .berth()
            .args(["notify", "--provider", "agy"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        serde_json::to_writer(child.stdin.take().unwrap(), &payload).unwrap();
        let output = support::finish(child);
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };

    let stdout = send(json!({
        "conversationId": "conv-42",
        "hookEventName": "PreInvocation",
        "invocationNum": 0,
        "lastUserInput": "<USER_REQUEST>\nFix parser bug\n</USER_REQUEST>",
        "transcriptPath": compact,
        "cwd": sandbox.project(),
        "pid": pid,
    }));
    assert_eq!(stdout, "{}\n");

    let sessions = sandbox.sessions(false);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["provider"], "agy");
    assert_eq!(sessions[0]["session_id"], "conv-42");
    assert_eq!(sessions[0]["status"], "running");
    assert_eq!(sessions[0]["title"], "Fix parser bug");
    assert_eq!(
        sessions[0]["cmdline"],
        json!(["agy", "--resume", "conv-42"])
    );

    send(json!({
        "conversationId": "conv-42",
        "hookEventName": "PreToolUse",
        "toolCall": {"id": "c1", "name": "ask_question", "args": {}},
        "pid": pid,
    }));
    assert_eq!(sandbox.sessions(false)[0]["status"], "waiting");

    send(json!({
        "conversationId": "conv-42",
        "hookEventName": "PostToolUse",
        "toolCall": {"id": "c1", "name": "ask_question", "args": {}},
        "pid": pid,
    }));
    assert_eq!(sandbox.sessions(false)[0]["status"], "running");

    send(json!({
        "conversationId": "conv-42",
        "hookEventName": "Stop",
        "fullyIdle": true,
        "terminationReason": "NO_TOOL_CALL",
        "pid": pid,
    }));
    assert_eq!(sandbox.sessions(false)[0]["status"], "done");
    assert_eq!(sandbox.sessions(false)[0]["turns_ended"], 1);

    let list_out = success(sandbox.berth().args(["list", "--json"]));
    let listed: Vec<Value> = serde_json::from_slice(&list_out.stdout).unwrap();
    let id = listed[0]["id"].as_str().unwrap();

    let final_out = success(sandbox.berth().args(["logs", id, "--final"]));
    assert_eq!(
        String::from_utf8_lossy(&final_out.stdout).trim(),
        "Parser bug is fixed."
    );

    let brief_out = success(
        sandbox
            .berth()
            .args(["logs", id, "--turns", "1", "--tools", "brief"]),
    );
    let brief_text = String::from_utf8_lossy(&brief_out.stdout);
    assert!(
        brief_text.contains("Tool: run_command cargo test"),
        "{brief_text}"
    );
}

#[test]
fn hook_clients_report_lifecycle_over_ipc() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    for provider in ["claude", "codebuddy", "codex", "grok"] {
        let sid = format!("{provider}-session");
        let pid = Some(std::process::id());
        sandbox.hook(provider, &sid, "SessionStart", pid);
        assert!(sandbox.sessions(false).is_empty());
        let assert_status = |event: &str, status: &str| {
            let sessions = sandbox.sessions(false);
            assert_eq!(sessions.len(), 1, "{provider} {event}: {sessions:?}");
            assert_eq!(sessions[0]["provider"], provider);
            assert_eq!(sessions[0]["session_id"], sid);
            assert_eq!(sessions[0]["status"], status, "{provider} {event}");
            assert_eq!(sessions[0]["cwd"], sandbox.project().to_str().unwrap());
            assert_eq!(sessions[0]["pid"], std::process::id());
        };

        sandbox.hook(provider, &sid, "UserPromptSubmit", pid);
        assert_status("UserPromptSubmit", "running");

        // CodeBuddy reports approval dialogs as a notification type rather
        // than a dedicated PermissionRequest event.
        if provider == "codebuddy" {
            sandbox.hook_notification(provider, &sid, "permission_prompt", pid);
        } else {
            sandbox.hook(provider, &sid, "PermissionRequest", pid);
        }
        assert_status("permission", "waiting");

        sandbox.hook(provider, &sid, "PostToolUse", pid);
        assert_status("PostToolUse", "running");

        sandbox.hook(provider, &sid, "Stop", pid);
        assert_status("Stop", "done");
        sandbox.hook(provider, &sid, "SessionEnd", Some(std::process::id()));
        assert!(sandbox.sessions(false).is_empty());
        assert!(sandbox.sessions(true).is_empty());
        let result =
            success(
                sandbox
                    .berth()
                    .args(["list", "--json", "--resumable", "--idle", "20m"]),
            );
        let sessions: Vec<Value> = serde_json::from_slice(&result.stdout).unwrap();
        assert!(
            sessions
                .iter()
                .any(|session| session["session_id"] == sid && session["status"] == "done")
        );
    }
}

#[test]
fn search_finds_inactive_sessions_across_providers_online_and_offline() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    for provider in ["claude", "codex", "grok"] {
        sandbox.hook(
            provider,
            &format!("{provider}-session"),
            "UserPromptSubmit",
            None,
        );
        sandbox.notify(
            provider,
            json!({
                "session_id": format!("{provider}-session"),
                "hook_event_name": "Stop",
                "cwd": sandbox.project(),
                "title": "Fix login flow"
            }),
        );
    }
    sandbox.notify(
        "pi",
        json!({
            "id": "pi-reporter", "status": {"pi-session": "idle"},
            "titles": {"pi-session": "Fix login flow"}
        }),
    );
    sandbox.notify(
        "opencode",
        json!({
            "id": "server", "status": {"closed-tab": "idle"},
            "titles": {"closed-tab": "Fix login flow"}
        }),
    );
    sandbox.notify(
        "opencode",
        json!({
            "id": "host", "status": {}, "tabs": ["closed-tab"]
        }),
    );
    let removed = sandbox.request(json!({
        "op": "remove", "provider": "grok", "session_id": "grok-session"
    }));
    assert_eq!(removed["status"], "ok");
    assert!(
        sandbox
            .sessions(false)
            .iter()
            .all(|s| s["provider"] == "pi")
    );
    for online in [true, false] {
        if !online {
            sandbox.stop();
        }
        let output = success(
            sandbox
                .berth()
                .args(["search", "--created-in", "3h", "--json"]),
        );
        let sessions: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(sessions.len(), 4, "{sessions:?}");
        assert!(
            sessions
                .windows(2)
                .all(|pair| { pair[0]["created_ms"].as_u64() >= pair[1]["created_ms"].as_u64() })
        );
        assert!(sessions.iter().any(|s| s["session_id"] == "closed-tab"));
        assert!(
            sessions.iter().all(|s| s["id"]
                .as_str()
                .is_some_and(|id| id.len() == 6 && id.chars().all(|c| c.is_ascii_alphanumeric()))),
            "{sessions:?}"
        );
        let output = success(
            sandbox
                .berth()
                .args(["search", "CLAUDE", "login", "--json"]),
        );
        let sessions: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["provider"], "claude");
        let output = success(sandbox.berth().args(["search", "not-found", "--json"]));
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            json!([])
        );
        let output = success(sandbox.berth().args(["search", "claude"]));
        let table = String::from_utf8(output.stdout).unwrap();
        assert!(table.contains("PROVIDER") && table.contains("CREATED"));
        assert!(table.contains("ID"));
        assert!(table.contains("claude-session"));
    }
}

#[test]
fn search_rejects_invalid_creation_windows() {
    let sandbox = Sandbox::new();
    for value in ["bad", "-3h", "1w", "999999999999999999999999999999d"] {
        let output = sandbox
            .berth()
            .args(["search", &format!("--created-in={value}")])
            .output()
            .unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("--created-in"), "{error}");
        assert!(!error.contains("panicked"), "{error}");
    }
    let output = sandbox
        .berth()
        .args(["search", "--created-in"])
        .output()
        .unwrap();
    assert!(!output.status.success());
}

#[test]
fn transcript_paths_roundtrip_through_notify_ipc_and_database() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    for provider in ["claude", "codex"] {
        let path = sandbox
            .root
            .path()
            .join(format!("{provider}-transcript.jsonl"));
        fs::write(&path, "").unwrap();
        sandbox.notify(
            provider,
            json!({
                "session_id":provider, "hook_event_name":"UserPromptSubmit",
                "pid": std::process::id(), "cwd":sandbox.project(), "transcript_path":path,
            }),
        );
        let listed = sandbox.sessions(false);
        let session = listed
            .iter()
            .find(|session| session["provider"] == provider)
            .unwrap();
        assert_eq!(session["transcript_path"], path.to_str().unwrap());
    }
    sandbox.stop();
    let output = success(sandbox.berth().args(["list", "--json"]));
    let offline: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(offline.len(), 2);
    assert!(
        offline
            .iter()
            .all(|session| session["transcript_path"].is_string())
    );
    sandbox.start();
    assert_eq!(sandbox.sessions(false).len(), 2);
    assert!(
        sandbox
            .sessions(false)
            .iter()
            .all(|session| session["transcript_path"].is_string())
    );
}

#[test]
fn logs_prints_the_full_transcript_and_a_tail() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let path = sandbox.root.path().join("claude-logs.jsonl");
    fs::write(
        &path,
        format!(
            "{}\n{}\n{}\n",
            json!({"sessionId":"s","type":"user","message":{"content":"Hello"}}),
            json!({"sessionId":"s","type":"assistant",
                "message":{"content":[{"type":"text","text":"First"}]}}),
            json!({"sessionId":"s","type":"assistant",
                "message":{"content":[{"type":"text","text":"Second"}]}}),
        ),
    )
    .unwrap();
    sandbox.notify(
        "claude",
        json!({
            "session_id":"s", "hook_event_name":"UserPromptSubmit",
            "pid": std::process::id(), "cwd":sandbox.project(), "transcript_path":path,
        }),
    );
    let output = success(sandbox.berth().args(["list", "--json"]));
    let sessions: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    let id = sessions
        .iter()
        .find(|session| session["session_id"] == "s")
        .and_then(|session| session["id"].as_str())
        .expect("listed session exposes its stable ID")
        .to_string();

    let output = success(sandbox.berth().args(["logs", &id]));
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("You: Hello"), "{text}");
    assert!(text.contains("Assistant: First"), "{text}");
    assert!(text.contains("Assistant: Second"), "{text}");

    let output = success(sandbox.berth().args(["logs", &id, "--tail", "1"]));
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(text.trim_end(), "Assistant: Second");
}

#[test]
fn logs_selects_the_final_reply_and_latest_turns() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let path = sandbox.root.path().join("claude-turns.jsonl");
    let rows = [
        json!({"sessionId":"t","type":"user","message":{"content":"first task"}}),
        json!({"sessionId":"t","type":"assistant","message":{"stop_reason":"end_turn",
            "content":[{"type":"text","text":"First done."}]}}),
        json!({"sessionId":"t","type":"system","subtype":"turn_duration"}),
        json!({"sessionId":"t","type":"user","message":{"content":"second task"}}),
        json!({"sessionId":"t","type":"user","isMeta":true,"message":{"content":"skill body"}}),
        json!({"sessionId":"t","type":"assistant","message":{"stop_reason":"tool_use",
            "content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo test"}}]}}),
        json!({"sessionId":"t","type":"user","message":{"content":[
            {"type":"tool_result","content":"test result: ok"}]}}),
        json!({"sessionId":"t","type":"assistant","message":{"stop_reason":"end_turn",
            "content":[{"type":"text","text":"Second done."}]}}),
        json!({"sessionId":"t","type":"system","subtype":"turn_duration"}),
    ];
    let body: String = rows.iter().map(|row| format!("{row}\n")).collect();
    fs::write(&path, body).unwrap();
    sandbox.notify(
        "claude",
        json!({
            "session_id":"t", "hook_event_name":"UserPromptSubmit",
            "pid": std::process::id(), "cwd":sandbox.project(), "transcript_path":path,
        }),
    );
    sandbox.notify(
        "claude",
        json!({"session_id":"t", "hook_event_name":"Stop", "pid": std::process::id()}),
    );
    let id = stable_id(&sandbox, "claude", "t");

    let output = success(sandbox.berth().args(["logs", &id, "--final"]));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "Second done.\n");
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output = success(
        sandbox
            .berth()
            .args(["logs", &id, "--turns", "1", "--tools", "brief"]),
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "You: second task\n\nTool: Bash cargo test\n\nResult: test result: ok\n\nAssistant: Second done.\n"
    );

    let output = success(sandbox.berth().args(["logs", &id, "--final", "--json"]));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["turns"][0]["final"], "Second done.");
    assert_eq!(value["turns"][0]["index"], 1);

    for args in [["--final", "--tools", "none"], ["--json", "--tail", "3"]] {
        let output = sandbox
            .berth()
            .arg("logs")
            .arg(&id)
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args:?} should be rejected");
    }
}

#[test]
fn logs_falls_back_to_tmux_capture_without_a_local_transcript() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let project = sandbox.project();
    let mut agent = sandbox.spawn_agent();
    let pid = agent.id();
    // OpenCode has no file-based transcript, so the pane is the only source.
    sandbox.notify(
        "opencode",
        json!({
            "id": pid.to_string(),
            "cwd": project,
            "status": {"s1": "busy"},
            "titles": {"s1": "Fix logs"},
        }),
    );
    sandbox.env.insert(
        "FIXTURE_TMUX_PANES".into(),
        format!("%7\t{pid}\tproject\t0\tshell\t{}", project.display()).into(),
    );
    sandbox.env.insert(
        "FIXTURE_TMUX_CAPTURE".into(),
        "You: hi\nAssistant: captured from tmux\n".into(),
    );

    let output = success(sandbox.berth().args(["logs", "s1"]));
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("captured from tmux"), "{text}");

    let output = success(sandbox.berth().args(["logs", "s1", "--tail", "1"]));
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(text.trim_end(), "Assistant: captured from tmux");

    let _ = agent.kill();
    let _ = agent.wait();
}

#[test]
fn logs_prefers_opencode_session_export_over_the_pane() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.notify(
        "opencode",
        json!({
            "id": std::process::id().to_string(),
            "cwd": sandbox.project(),
            "status": {"s1": "busy"},
            "titles": {"s1": "Fix logs"},
        }),
    );
    sandbox.env.insert(
        "FIXTURE_OPENCODE_EXPORT".into(),
        json!({
            "info": {"id": "s1"},
            "messages": [
                {"type": "user", "text": "Hello"},
                {"type": "assistant", "content": [
                    {"type": "reasoning", "text": "private"},
                    {"type": "text", "text": "Hi there"},
                ]},
            ]
        })
        .to_string()
        .into(),
    );
    // A pane exists, but the export must win.
    sandbox.env.insert(
        "FIXTURE_TMUX_PANES".into(),
        format!(
            "%7\t{}\tproject\t0\tshell\t{}",
            std::process::id(),
            sandbox.project().display()
        )
        .into(),
    );
    sandbox
        .env
        .insert("FIXTURE_TMUX_CAPTURE".into(), "pane content".into());

    let output = success(sandbox.berth().args(["logs", "s1"]));
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("You: Hello"), "{text}");
    assert!(text.contains("Assistant: Hi there"), "{text}");
    assert!(!text.contains("pane content"), "{text}");
    assert!(!text.contains("private"), "{text}");
}

#[test]
fn codex_source_tracks_current_client_when_resuming_across_cli_and_desktop() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let sessions_dir = sandbox.root.path().join("codex/sessions");
    fs::create_dir_all(&sessions_dir).unwrap();
    let transcript = sessions_dir.join("rollout-s.jsonl");
    for (originator, original_client, expected) in [
        (Some("Codex Desktop"), "codex-tui", "desktop"),
        (None, "Codex Desktop", "cli"),
        (Some("codex_work_desktop"), "codex-tui", "desktop"),
    ] {
        fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({"type":"session_meta","payload":{
                    "id":"s", "originator":original_client
                }})
            ),
        )
        .unwrap();
        // Only the notify process receives the client's environment; the
        // already-running server must use the forwarded identity.
        if let Some(originator) = originator {
            sandbox.env.insert(
                "CODEX_INTERNAL_ORIGINATOR_OVERRIDE".into(),
                originator.into(),
            );
        } else {
            sandbox
                .env
                .remove(OsStr::new("CODEX_INTERNAL_ORIGINATOR_OVERRIDE"));
        }
        for event in ["UserPromptSubmit", "PreToolUse", "PostToolUse", "Stop"] {
            sandbox.notify(
                "codex",
                json!({
                    "session_id":"s", "hook_event_name":event,
                    "pid":std::process::id(), "transcript_path":transcript
                }),
            );
            let sessions = sandbox.sessions(false);
            assert_eq!(sessions.len(), 1, "{sessions:?}");
            assert_eq!(sessions[0]["source"], expected, "{event}");
        }
    }
    sandbox.stop();
    let output = success(sandbox.berth().args(["list", "--json"]));
    let offline: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(offline[0]["source"], "desktop");
}

#[test]
fn codex_titles_refresh_from_index_without_hook_events() {
    use std::io::Write;

    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.hook("codex", "s", "UserPromptSubmit", None);
    assert!(sandbox.sessions(false)[0]["title"].is_null());

    let mut index = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(sandbox.root.path().join("codex/session_index.jsonl"))
        .unwrap();
    for title in ["Original title", "Manually renamed title"] {
        writeln!(
            index,
            "{}",
            json!({"id": "s", "thread_name": title, "updated_at": "2026-09-22T00:00:00Z"})
        )
        .unwrap();
        // Index titles reach the store through the server's OS filesystem
        // watcher, not a periodic timer or synchronous list read.
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let sessions = sandbox.sessions(false);
            if sessions[0]["title"] == title {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "title did not refresh from session index: {sessions:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    sandbox.stop();
    let offline = success(sandbox.berth().args(["list", "--json", "--resumable"]));
    let sessions: Vec<Value> = serde_json::from_slice(&offline.stdout).unwrap();
    assert_eq!(sessions[0]["title"], "Manually renamed title");
}

#[test]
fn plugin_clients_report_snapshots_and_blocking_over_ipc() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    for provider in ["omp", "opencode", "pi"] {
        sandbox.notify(
            provider,
            json!({
                "id": "fixture", "cwd": sandbox.project(),
                "status": {"busy-session": "busy", "idle-session": "idle"},
                "blocking": ["busy-session"],
                "titles": {"busy-session": "Fix the hook"},
            }),
        );
        let sessions = sandbox.sessions(false);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0]["status"], "waiting");
        assert_eq!(sessions[0]["title"], "Fix the hook");
        assert_eq!(sessions[1]["status"], "idle");
        sandbox.notify(
            provider,
            json!({
                "id": "fixture", "cwd": sandbox.project(),
                "status": {"busy-session": "busy"}, "blocking": [],
            }),
        );
        let sessions = sandbox.sessions(false);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["status"], "running");
        sandbox.notify(provider, json!({"id": "fixture", "status": {}}));
        assert!(sandbox.sessions(false).is_empty());
    }
}

#[test]
fn concurrent_servers_isolate_ipc_state_and_restarts() {
    let mut first = Sandbox::new();
    let mut second = Sandbox::new();
    first.start();
    second.start();
    assert_ne!(first.endpoint, second.endpoint);
    assert!(first.sessions(false).is_empty());
    assert!(second.sessions(false).is_empty());
    first.hook("codex", "first", "UserPromptSubmit", None);
    second.hook("codex", "second", "PermissionRequest", None);
    assert_eq!(first.sessions(false)[0]["session_id"], "first");
    assert_eq!(second.sessions(false)[0]["session_id"], "second");

    let duplicate = support::finish(
        first
            .berth()
            .arg("server")
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    assert!(!duplicate.status.success());
    first.stop();
    let offline = success(first.berth().args(["list", "--json", "--resumable"]));
    let sessions: Vec<Value> = serde_json::from_slice(&offline.stdout).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["session_id"], "first");
    first.start();
    let sessions = first.sessions(true);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["session_id"], "first");
    let sessions = second.sessions(false);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["session_id"], "second");
    for sandbox in [&first, &second] {
        assert!(
            sandbox
                .root
                .path()
                .join("state/agent-berth/state.redb")
                .is_file()
        );
        assert!(
            sandbox
                .root
                .path()
                .join("state/agent-berth/server.pid")
                .is_file()
        );
    }
}

#[test]
fn setup_installs_all_hooks_in_disposable_client_homes() {
    let sandbox = Sandbox::new();
    success(sandbox.berth().args(["setup", "--no-service"]));
    for (provider, file) in [
        ("agy", "gemini/config/hooks.json"),
        ("claude", "claude/settings.json"),
        ("codebuddy", "codebuddy/settings.json"),
        ("codex", "codex/hooks.json"),
        ("grok", "grok/hooks/agent-berth.json"),
        ("dsh", "dsh/agent-berth/plugin.mjs"),
        ("omp", "omp/extensions/agent-berth.ts"),
        ("opencode", "config/opencode/plugins/agent-berth.js"),
        ("pi", "pi/extensions/agent-berth.ts"),
    ] {
        let contents = fs::read_to_string(sandbox.root.path().join(file)).unwrap();
        if provider == "agy" {
            let config: Value = serde_json::from_str(&contents).unwrap();
            let command = config["agent-berth"]["SessionStart"][0]["command"]
                .as_str()
                .unwrap();
            let binary = command
                .strip_suffix(" notify --provider agy")
                .unwrap()
                .trim_matches('"');
            assert_eq!(Path::new(binary), support::berth_bin());
        } else if matches!(provider, "claude" | "codebuddy" | "codex" | "grok") {
            let config: Value = serde_json::from_str(&contents).unwrap();
            let command = config["hooks"]["SessionStart"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap();
            let binary = command
                .strip_suffix(&format!(" notify --provider {provider}"))
                .unwrap()
                .trim_matches('"');
            assert_eq!(Path::new(binary), support::berth_bin());
        } else {
            assert!(contents.contains("node:net"), "{provider}");
            assert!(
                contents.contains(&format!("provider: \"{provider}\"")),
                "{provider}"
            );
        }
    }
    // The Harness composes its machine-wide patch layer into every profile, so
    // the plugin row reaches the app's own profile too.
    let patch = fs::read_to_string(sandbox.root.path().join("dsh/cordis.patch.yml")).unwrap();
    assert!(patch.contains("name: ./agent-berth/plugin.mjs"));
    for service in [
        "config/systemd/user/agent-berth.service",
        "home/Library/LaunchAgents/com.agent-berth.server.plist",
    ] {
        assert!(!sandbox.root.path().join(service).exists(), "{service}");
    }
}

#[test]
fn resume_passes_namespace_and_config_to_every_tmux_command() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.hook("codex", "resume-session", "UserPromptSubmit", None);
    success(sandbox.berth().args(["resume", "--dry-run"]));
    assert_eq!(
        fs::read_dir(sandbox.root.path().join("tmux-log"))
            .unwrap()
            .count(),
        0
    );
    success(sandbox.berth().arg("resume"));
    let logs: Vec<_> = fs::read_dir(sandbox.root.path().join("tmux-log"))
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert_eq!(logs.len(), 4, "{logs:?}");
    let prefix = format!(
        "-u\n-L\n{}\n-f\n{}\n",
        sandbox.namespace,
        sandbox.root.path().join("tmux.conf").display()
    );
    assert!(logs.iter().all(|log| log.starts_with(&prefix)), "{logs:?}");
    assert!(logs.iter().any(
        |log| log.contains("\n-C\nattach\n-t\n=project\n--stdin--\n")
            && log.ends_with("detach-client\n")
    ));
    assert!(
        logs.iter()
            .any(|log| log.ends_with("\n--\ncodex\nresume\nresume-session"))
    );
}

#[test]
fn omp_resumes_with_omp_resume_and_disambiguates_self_identity() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.notify(
        "omp",
        json!({
            "id": "omp-reporter",
            "cwd": sandbox.project(),
            "status": {"omp-session": "busy"},
            "titles": {"omp-session": "Fix omp support"},
        }),
    );
    let expected_id = stable_id(&sandbox, "omp", "omp-session");

    let session_file = sandbox
        .root
        .path()
        .join("omp/sessions/--project--/2026_omp-session.jsonl");
    let output = success(
        sandbox
            .berth()
            .env("PI_SESSION_ID", "omp-session")
            .env("PI_SESSION_FILE", &session_file)
            .arg("self"),
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected_id);

    let output = success(
        sandbox
            .berth()
            .env("PI_SESSION_ID", "omp-session")
            .arg("self"),
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected_id);

    success(sandbox.berth().arg("resume"));
    let logs = recorded(&sandbox.root.path().join("tmux-log"), "txt");
    assert!(
        logs.iter()
            .any(|log| log.ends_with("\n--\nomp\n--resume\nomp-session")),
        "{logs:?}"
    );
}

#[test]
fn new_starts_the_command_in_a_window_of_the_directory_session() {
    let sandbox = Sandbox::new();
    let output = success(
        sandbox
            .berth()
            .args(["new", "claude", "--model", "opus", "--help"]),
    );
    // The fixture's tmux reports `%1` for every new window.
    assert_eq!(String::from_utf8_lossy(&output.stdout), "%1\n");
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(
        text.contains("started claude --model opus --help in tmux project window claude"),
        "{text}"
    );
    let logs = recorded(&sandbox.root.path().join("tmux-log"), "txt");
    let project = sandbox.project().display().to_string();
    assert!(
        logs.iter()
            .any(|log| log.ends_with(&format!("\nnew\n-d\n-c\n{project}\n-s\nproject"))),
        "{logs:?}"
    );
    // AGENT_BERTH_* overrides reach the agent, so its hooks report to this
    // sandbox's server rather than the tmux server's startup environment.
    let window = format!(
        "\n-t\n=project\n-e\nAGENT_BERTH_SOCK={}\n-e\nAGENT_BERTH_TMUX_CONFIG={}\n-e\nAGENT_BERTH_TMUX_SOCKET={}\n-n\nclaude\n-c\n{project}\n--\nclaude\n--model\nopus\n--help",
        sandbox.endpoint,
        sandbox.root.path().join("tmux.conf").display(),
        sandbox.namespace,
    );
    assert!(
        logs.iter()
            .any(|log| log.contains("new-window") && log.ends_with(&window)),
        "{logs:?}"
    );
}

#[test]
fn new_wait_prints_the_session_id_once_the_agent_reports() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let mut agent = sandbox.spawn_agent();
    let pid = agent.id();
    // The fixture's tmux reports `%1` for the new window and lists it as
    // running the live agent process.
    sandbox.env.insert(
        "FIXTURE_TMUX_PANES".into(),
        format!(
            "%1\t{pid}\tproject\t0\tclaude\t{}",
            sandbox.project().display()
        )
        .into(),
    );
    let child = sandbox
        .berth()
        .args(["new", "--wait", "--timeout", "10s", "claude"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    sandbox.notify(
        "claude",
        json!({
            "session_id": "fresh", "hook_event_name": "UserPromptSubmit",
            "pid": pid, "cwd": sandbox.project(),
        }),
    );
    let output = support::finish(child);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        stable_id(&sandbox, "claude", "fresh")
    );
    assert!(
        stderr.contains("started claude in tmux project window claude (pane %1)"),
        "{stderr}"
    );
    let _ = agent.kill();
    let _ = agent.wait();
}

#[test]
fn new_wait_fails_when_the_pane_closes_and_times_out_without_a_report() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    // No pane list at all: the window is gone before any report.
    let output = sandbox
        .berth()
        .args(["new", "--wait", "claude"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("exited before reporting"), "{stderr}");
    assert!(output.stdout.is_empty());

    sandbox.env.insert(
        "FIXTURE_TMUX_PANES".into(),
        format!(
            "%1\t{}\tproject\t0\tclaude\t{}",
            std::process::id(),
            sandbox.project().display()
        )
        .into(),
    );
    let output = sandbox
        .berth()
        .args(["new", "--wait", "--timeout", "1s", "claude"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("has not reported within 1s"), "{stderr}");
    assert!(output.stdout.is_empty());
}

#[test]
fn new_names_the_delegator_in_the_window_environment() {
    let mut sandbox = Sandbox::new();
    let log = sandbox.root.path().join("tmux-log");
    let window_env = |sandbox: &Sandbox, args: &[&str]| {
        success(sandbox.berth().arg("new").args(args).arg("claude"));
        let logs = recorded(&log, "txt");
        let window = logs
            .iter()
            .find(|log| log.contains("new-window"))
            .cloned()
            .unwrap_or_default();
        for path in fs::read_dir(&log).unwrap() {
            fs::remove_file(path.unwrap().path()).unwrap();
        }
        window
    };
    // A caller that is not a tracked agent names no delegator.
    assert!(!window_env(&sandbox, &[]).contains("AGENT_BERTH_DELEGATOR"));
    // One that is names itself, unless told otherwise.
    sandbox
        .env
        .insert("CLAUDE_CODE_SESSION_ID".into(), "orchestrator".into());
    let own = agent_berth_id("claude", "orchestrator");
    assert!(
        window_env(&sandbox, &[]).contains(&format!("\n-e\nAGENT_BERTH_DELEGATOR={own}\n-n\n"))
    );
    assert!(
        window_env(&sandbox, &["--delegator", "boss12"])
            .contains("\n-e\nAGENT_BERTH_DELEGATOR=boss12\n-n\n")
    );
    assert!(!window_env(&sandbox, &["--no-delegator"]).contains("AGENT_BERTH_DELEGATOR"));
    // The caller's own delegator is not forwarded as an override.
    sandbox
        .env
        .insert("AGENT_BERTH_DELEGATOR".into(), "grand1".into());
    let window = window_env(&sandbox, &[]);
    assert!(!window.contains("grand1"), "{window}");
    assert!(window.contains(&format!("AGENT_BERTH_DELEGATOR={own}")));
}

/// The stable id agent-berth derives for a provider's native session id,
/// read back from the binary so the test does not reimplement the hash.
fn agent_berth_id(provider: &str, session_id: &str) -> String {
    let mut store = agent_berth::Store::default();
    store
        .update(
            provider,
            json!({"session_id": session_id, "hook_event_name": "UserPromptSubmit"}),
        )
        .unwrap();
    store.listed().remove(0).id()
}

#[test]
fn delegators_are_captured_from_reports_and_searchable() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let pid = Some(std::process::id());
    sandbox
        .env
        .insert("AGENT_BERTH_DELEGATOR".into(), "boss12".into());
    sandbox.hook("codex", "child", "UserPromptSubmit", pid);
    sandbox.notify(
        "pi",
        json!({"id": "pi-reporter", "status": {"pi-child": "busy"}}),
    );
    sandbox.env.remove(OsStr::new("AGENT_BERTH_DELEGATOR"));
    // A report without the variable keeps the stored delegator.
    sandbox.hook("codex", "child", "Stop", pid);
    // Another process, or a new prompt from the same one would prune the
    // finished session.
    sandbox.hook("codex", "solo", "UserPromptSubmit", None);
    for restart in [false, true] {
        if restart {
            sandbox.stop();
            sandbox.start();
            // The plugin keeps heartbeating without the variable.
            sandbox.notify(
                "pi",
                json!({"id": "pi-reporter", "status": {"pi-child": "idle"}}),
            );
        }
        let sessions = sandbox.sessions(false);
        let delegator = |sid: &str| {
            sessions
                .iter()
                .find(|session| session["session_id"] == sid)
                .map(|session| session["delegator"].clone())
                .unwrap_or_else(|| panic!("no session {sid} in {sessions:?}"))
        };
        assert_eq!(delegator("child"), "boss12");
        assert_eq!(delegator("pi-child"), "boss12");
        assert!(delegator("solo").is_null());
        let output =
            success(
                sandbox
                    .berth()
                    .args(["search", "--delegated-by", "boss12", "--json"]),
            );
        let found: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        let mut ids: Vec<&str> = found
            .iter()
            .map(|session| session["session_id"].as_str().unwrap())
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, ["child", "pi-child"]);
        let output = success(sandbox.berth().args(["search", "boss12", "--json"]));
        let found: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(found.len(), 2, "{found:?}");
        let output =
            success(
                sandbox
                    .berth()
                    .args(["search", "--delegated-by", "other1", "--json"]),
            );
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            json!([])
        );
    }
}

#[test]
fn reply_reaches_the_delegator_and_agents_sign_their_messages() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let log = sandbox.root.path().join("tmux-log");
    sandbox.hook("codex", "boss", "UserPromptSubmit", None);
    let boss = stable_id(&sandbox, "codex", "boss");
    sandbox
        .env
        .insert("AGENT_BERTH_DELEGATOR".into(), boss.clone().into());
    sandbox.hook(
        "claude",
        "child",
        "UserPromptSubmit",
        Some(std::process::id()),
    );
    sandbox
        .env
        .insert("CLAUDE_CODE_SESSION_ID".into(), "child".into());
    let child = stable_id(&sandbox, "claude", "child");

    // The environment names the delegator, and the sender signs the message.
    let output = success(sandbox.berth().args(["reply", "done"]));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "sent to codex boss (turns_ended 0)"
    );
    assert_eq!(
        recorded(&log, "send"),
        vec![format!(
            "codex\nqueue\n--thread\nboss\n--message\n[agent-berth message from {child} (claude)]\n\ndone"
        )]
    );

    // Without the variable, the caller's own session names the delegator.
    sandbox.env.remove(OsStr::new("AGENT_BERTH_DELEGATOR"));
    success(sandbox.berth().args(["reply", "--raw", "again"]));
    let logs = recorded(&log, "send");
    assert!(
        logs.contains(&"codex\nqueue\n--thread\nboss\n--message\nagain".to_string()),
        "{logs:?}"
    );

    // Plain `send` from an agent is signed too; `--raw` leaves it bare.
    success(sandbox.berth().args(["send", "--raw", &boss, "bare"]));
    success(sandbox.berth().args(["send", &boss, "signed"]));
    let logs = recorded(&log, "send");
    assert!(
        logs.contains(&"codex\nqueue\n--thread\nboss\n--message\nbare".to_string()),
        "{logs:?}"
    );
    assert!(
        logs.iter().any(|entry| entry.ends_with(&format!(
            "[agent-berth message from {child} (claude)]\n\nsigned"
        ))),
        "{logs:?}"
    );

    // A caller with no identity has no delegator to reply to.
    sandbox.env.remove(OsStr::new("CLAUDE_CODE_SESSION_ID"));
    let output = sandbox.berth().args(["reply", "lost"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no delegator"), "{stderr}");
}

#[test]
fn new_requires_a_command() {
    let sandbox = Sandbox::new();
    let output = sandbox.berth().arg("new").output().unwrap();
    assert!(!output.status.success());
    assert!(recorded(&sandbox.root.path().join("tmux-log"), "txt").is_empty());
}

#[test]
fn resume_pattern_matches_single_session() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.hook("codex", "alpha", "UserPromptSubmit", None);
    sandbox.hook("codex", "beta", "UserPromptSubmit", None);
    let output = success(sandbox.berth().args(["resume", "--dry-run", "alpha"]));
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("codex alpha"), "{text}");
    assert!(!text.contains("codex beta"), "{text}");
}

#[test]
fn list_resumable_here_filters_to_current_directory() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.hook("codex", "here", "UserPromptSubmit", None);
    sandbox.notify(
        "opencode",
        json!({
            "id": "p", "cwd": sandbox.root.path(), "status": {"there": "busy"},
        }),
    );
    let output = success(
        sandbox
            .berth()
            .args(["list", "--json", "--resumable", "--here"]),
    );
    let sessions: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0]["session_id"], "here");
}

#[test]
fn rm_hides_selected_sessions_until_they_report_again() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    for sid in ["drop-a", "drop-b", "keep"] {
        sandbox.hook("claude", sid, "UserPromptSubmit", None);
    }
    sandbox.env.insert("FIXTURE_FZF_PICK".into(), "drop".into());
    success(sandbox.berth().arg("rm"));
    let sessions = sandbox.sessions(false);
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0]["session_id"], "keep");

    sandbox.hook("claude", "drop-a", "PermissionRequest", None);
    let sessions = sandbox.sessions(false);
    assert_eq!(sessions.len(), 2, "{sessions:?}");
    assert!(
        sessions
            .iter()
            .any(|session| session["session_id"] == "drop-a"),
        "{sessions:?}"
    );

    sandbox.hook("claude", "drop-a", "Stop", None);
    let sessions = sandbox.sessions(false);
    assert!(
        !sessions
            .iter()
            .any(|session| session["session_id"] == "drop-a"),
        "{sessions:?}"
    );
}

#[test]
fn plugin_idle_heartbeat_does_not_restore_a_removed_session() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let me = std::process::id();
    sandbox.notify(
        "dsh",
        json!({
            "id": "gone", "pid": me, "cwd": "/work", "status": {"gone": "idle"}
        }),
    );
    sandbox.env.insert("FIXTURE_FZF_PICK".into(), "gone".into());
    success(sandbox.berth().args(["rm", "gone"]));
    assert!(sandbox.sessions(false).is_empty());

    sandbox.notify(
        "dsh",
        json!({
            "id": "gone", "pid": me, "cwd": "/work", "status": {"gone": "idle"}
        }),
    );
    assert!(sandbox.sessions(false).is_empty());

    sandbox.notify(
        "dsh",
        json!({
            "id": "gone", "pid": me, "cwd": "/work", "status": {"gone": "busy"}
        }),
    );
    let sessions = sandbox.sessions(false);
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0]["status"], "running");

    sandbox.notify(
        "dsh",
        json!({
            "id": "gone", "pid": me, "cwd": "/work", "status": {"gone": "idle"}
        }),
    );
    assert!(sandbox.sessions(false).is_empty());
}

#[test]
fn codex_hook_without_pid_detects_agent_and_tmux_pane() {
    use std::io::Write;
    use std::process::Stdio;

    let mut sandbox = Sandbox::new();
    let mut paths: Vec<_> = std::env::split_paths(&sandbox.env[OsStr::new("PATH")]).collect();
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    sandbox
        .env
        .insert("PATH".into(), std::env::join_paths(paths).unwrap());
    sandbox
        .env
        .insert("FIXTURE_BERTH_BIN".into(), support::berth_bin().into());
    sandbox.start();

    let mut agent = sandbox
        .command(
            sandbox
                .root
                .path()
                .join("bin")
                .join(format!("codex{}", std::env::consts::EXE_SUFFIX)),
        )
        .arg("test-hook")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = agent.id();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let payload = json!({
            "session_id": "codex-no-pid",
            "hook_event_name": "UserPromptSubmit",
            "cwd": sandbox.project(),
        });
        write!(agent.stdin.take().unwrap(), "{payload}").unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !sandbox.root.path().join("agent-report.txt").exists() {
            assert!(agent.try_wait().unwrap().is_none(), "Codex fixture exited");
            assert!(Instant::now() < deadline, "Codex hook did not finish");
            std::thread::sleep(Duration::from_millis(25));
        }
        let sessions = sandbox.sessions(false);
        assert_eq!(sessions.len(), 1, "{sessions:?}");
        assert_eq!(sessions[0]["pid"], pid);

        sandbox.env.insert(
            "FIXTURE_TMUX_PANES".into(),
            format!(
                "%7\t{pid}\tproject\t0\tcodex\t{}",
                sandbox.project().display()
            )
            .into(),
        );
        let output = success(sandbox.berth().args(["attach", "--dry-run"]));
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.starts_with("%7\t"), "{text}");
        assert!(text.contains("\tcodex\trunning\t"), "{text}");
        assert!(text.contains("codex-no-pid"), "{text}");
    }));
    let _ = agent.kill();
    let _ = agent.wait();
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

#[test]
fn attach_resolves_active_agent_pane_and_attaches() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let project = sandbox.project();
    fs::create_dir_all(project.join(".git")).unwrap();
    fs::write(project.join(".git/HEAD"), "ref: refs/heads/attach-work\n").unwrap();

    let mut agent = sandbox.spawn_agent();
    let pid = agent.id();
    sandbox.notify(
        "pi",
        json!({
            "id": pid.to_string(),
            "cwd": project,
            "status": {"s1": "busy"},
            "titles": {"s1": "Fix attach command"},
        }),
    );
    sandbox.env.insert(
        "FIXTURE_TMUX_PANES".into(),
        format!("%7\t{pid}\tproject\t0\tshell\t{}", project.display()).into(),
    );

    let dry = success(sandbox.berth().args(["attach", "--dry-run"]));
    let text = String::from_utf8_lossy(&dry.stdout);
    assert!(text.contains("Fix attach command"), "{text}");
    assert!(text.contains("attach-work"), "{text}");
    assert!(text.contains("\tproject\t"), "{text}");

    sandbox
        .env
        .insert("FIXTURE_FZF_PICK".into(), "Fix attach".into());
    sandbox.notify(
        "pi",
        json!({
            "id": pid.to_string(),
            "cwd": project,
            "status": {"s1": "busy"},
            "titles": {"s1": "Fix attach command"},
        }),
    );
    success(sandbox.berth().arg("attach"));
    let logs: Vec<String> = fs::read_dir(sandbox.root.path().join("tmux-log"))
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    let joined = logs.join("\n---\n");
    assert!(joined.contains("select-window\n-t\n=project:0"), "{joined}");
    assert!(joined.contains("select-pane\n-t\n%7"), "{joined}");
    assert!(joined.contains("attach\n-t\n=project"), "{joined}");

    let _ = agent.kill();
    let _ = agent.wait();
}

#[test]
fn attach_session_scopes_panes_to_current_session() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let mut agent = sandbox.spawn_agent();
    let pid = agent.id();
    sandbox.notify(
        "pi",
        json!({
            "id": pid.to_string(),
            "cwd": sandbox.project(),
            "status": {"s1": "busy"},
        }),
    );
    sandbox.env.insert(
        "FIXTURE_TMUX_PANES".into(),
        format!(
            "%7\t{pid}\tproject\t0\tshell\t{}",
            sandbox.project().display()
        )
        .into(),
    );
    success(sandbox.berth().args(["attach", "--session", "--dry-run"]));
    let logs: Vec<String> = fs::read_dir(sandbox.root.path().join("tmux-log"))
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert!(
        logs.iter().any(|log| log.contains("list-panes\n-s")),
        "{logs:?}"
    );
    let _ = agent.kill();
    let _ = agent.wait();
}

fn stable_id(sandbox: &Sandbox, provider: &str, session_id: &str) -> String {
    let output = success(sandbox.berth().args(["list", "--json"]));
    let sessions: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    sessions
        .iter()
        .find(|session| session["provider"] == provider && session["session_id"] == session_id)
        .unwrap_or_else(|| panic!("no {provider} session {session_id} in {sessions:?}"))["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Message logs written by the fixture with the given extension. tmux records
/// `<pid>.txt` per invocation; provider CLI calls record `<pid>.send`.
fn recorded(dir: &Path, extension: &str) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == extension))
        .map(|path| fs::read_to_string(path).unwrap())
        .collect()
}

#[test]
fn send_uses_codex_queue_for_a_codex_session() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.hook("codex", "queue-target", "UserPromptSubmit", None);
    let id = stable_id(&sandbox, "codex", "queue-target");
    success(sandbox.berth().args(["send", &id, "ship it"]));
    let logs = recorded(&sandbox.root.path().join("tmux-log"), "send");
    assert_eq!(
        logs,
        vec!["codex\nqueue\n--thread\nqueue-target\n--message\nship it".to_string()]
    );
}

#[test]
fn send_joins_positional_arguments_into_one_message() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.hook("codex", "join-target", "UserPromptSubmit", None);
    let id = stable_id(&sandbox, "codex", "join-target");
    success(sandbox.berth().args(["send", &id, "hello", "world"]));
    let logs = recorded(&sandbox.root.path().join("tmux-log"), "send");
    assert_eq!(
        logs,
        vec!["codex\nqueue\n--thread\njoin-target\n--message\nhello world".to_string()]
    );
}

#[test]
fn send_reads_the_message_from_stdin_when_omitted() {
    use std::io::Write;

    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.hook("codex", "stdin-target", "UserPromptSubmit", None);
    let id = stable_id(&sandbox, "codex", "stdin-target");
    let mut child = sandbox
        .berth()
        .args(["send", &id])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"line one\nline two\n")
        .unwrap();
    let output = support::finish(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let logs = recorded(&sandbox.root.path().join("tmux-log"), "send");
    assert_eq!(
        logs,
        vec!["codex\nqueue\n--thread\nstdin-target\n--message\nline one\nline two".to_string()]
    );
}

#[test]
fn send_uses_opencode_prompt_api_for_an_opencode_session() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.notify(
        "opencode",
        json!({"id": "server", "status": {"run-target": "busy"}}),
    );
    let id = stable_id(&sandbox, "opencode", "run-target");
    success(sandbox.berth().args(["send", &id, "keep going"]));
    let logs = recorded(&sandbox.root.path().join("tmux-log"), "send");
    assert_eq!(logs.len(), 1, "{logs:?}");
    let log = &logs[0];
    assert!(
        log.starts_with("opencode\napi\nsession.prompt\n--param\nsessionID=run-target\n--data\n"),
        "{log}"
    );
    assert!(log.contains("\"text\":\"keep going\""), "{log}");
    assert!(log.contains("\"delivery\":\"queue\""), "{log}");
}

/// Start a live agent process and report it as a Claude session in pane `%7`.
fn claude_pane_session(sandbox: &mut Sandbox) -> (Agent, String) {
    let agent = sandbox.spawn_agent();
    let pid = agent.id();
    sandbox.env.insert(
        "FIXTURE_TMUX_PANES".into(),
        format!(
            "%7\t{pid}\tproject\t0\tshell\t{}",
            sandbox.project().display()
        )
        .into(),
    );
    sandbox.notify(
        "claude",
        json!({
            "session_id": "pane-target", "hook_event_name": "UserPromptSubmit",
            "pid": pid, "cwd": sandbox.project(),
        }),
    );
    let id = stable_id(sandbox, "claude", "pane-target");
    (agent, id)
}

#[test]
fn list_json_includes_the_tmux_pane_a_session_runs_in() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let (mut agent, id) = claude_pane_session(&mut sandbox);
    sandbox.hook("claude", "nowhere", "UserPromptSubmit", None);
    let output = success(sandbox.berth().args(["list", "--json"]));
    let sessions: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    let in_pane = sessions.iter().find(|session| session["id"] == id).unwrap();
    assert_eq!(in_pane["tmux_pane"]["id"], "%7", "{in_pane}");
    assert_eq!(in_pane["tmux_pane"]["session"], "project");
    assert_eq!(in_pane["tmux_pane"]["window"], "0");
    let elsewhere = sessions
        .iter()
        .find(|session| session["session_id"] == "nowhere")
        .unwrap();
    assert!(elsewhere.get("tmux_pane").is_none(), "{elsewhere}");
    let _ = agent.kill();
    let _ = agent.wait();
}

#[test]
fn search_finds_the_agent_a_tmux_pane_shows() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let (mut agent, id) = claude_pane_session(&mut sandbox);
    sandbox.hook("claude", "nowhere", "UserPromptSubmit", None);
    let output = success(
        sandbox
            .berth()
            .args(["search", "--tmux-pane", "%7", "--json"]),
    );
    let sessions: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0]["id"], id);
    assert_eq!(sessions[0]["tmux_pane"]["id"], "%7");
    let output = success(
        sandbox
            .berth()
            .args(["search", "--tmux-pane", "%8", "--json"]),
    );
    let sessions: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert!(sessions.is_empty(), "{sessions:?}");
    let _ = agent.kill();
    let _ = agent.wait();
}

#[test]
fn send_types_into_the_agent_tmux_pane() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let (mut agent, id) = claude_pane_session(&mut sandbox);
    success(
        sandbox
            .berth()
            .args(["send", &id, "first line\nsecond line"]),
    );
    let joined = recorded(&sandbox.root.path().join("tmux-log"), "txt").join("\n===\n");
    assert!(
        joined.contains("send-keys\n-l\n-t\n%7\n--\nfirst line"),
        "{joined}"
    );
    assert!(joined.contains("send-keys\n-t\n%7\nC-j"), "{joined}");
    assert!(
        joined.contains("send-keys\n-l\n-t\n%7\n--\nsecond line"),
        "{joined}"
    );
    assert!(joined.contains("send-keys\n-t\n%7\nEnter"), "{joined}");
    let _ = agent.kill();
    let _ = agent.wait();
}

#[test]
fn stop_kills_the_pane_showing_the_session() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let (mut agent, id) = claude_pane_session(&mut sandbox);
    let log = sandbox.root.path().join("tmux-log");
    let output = success(sandbox.berth().args(["stop", "--dry-run", &id]));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("would kill tmux pane %7 showing claude {id}")
    );
    assert!(
        !recorded(&log, "txt")
            .iter()
            .any(|log| log.contains("kill-pane"))
    );
    let output = success(sandbox.berth().args(["stop", &id]));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("killed tmux pane %7 showing claude {id}")
    );
    assert!(
        recorded(&log, "txt")
            .iter()
            .any(|log| log.ends_with("kill-pane\n-t\n%7")),
        "{:?}",
        recorded(&log, "txt")
    );
    sandbox.hook("claude", "nowhere", "UserPromptSubmit", None);
    let nowhere = stable_id(&sandbox, "claude", "nowhere");
    let output = sandbox.berth().args(["stop", &nowhere]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("is not showing in any terminal pane"),
        "{stderr}"
    );
    let _ = agent.kill();
    let _ = agent.wait();
}

#[test]
fn send_types_hyphen_text_literally_and_drops_trailing_newlines() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let (mut agent, id) = claude_pane_session(&mut sandbox);
    success(sandbox.berth().args(["send", &id, "--not-a-flag;\n\n"]));
    let joined = recorded(&sandbox.root.path().join("tmux-log"), "txt").join("\n===\n");
    assert!(
        joined.contains("send-keys\n-l\n-t\n%7\n--\n--not-a-flag\\;"),
        "{joined}"
    );
    assert!(!joined.contains("send-keys\n-t\n%7\nC-j"), "{joined}");
    assert_eq!(
        joined.matches("send-keys\n-t\n%7\nEnter").count(),
        1,
        "{joined}"
    );
    let _ = agent.kill();
    let _ = agent.wait();
}

#[test]
fn send_rejects_a_session_without_a_command_or_pane() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.hook("claude", "nowhere", "UserPromptSubmit", None);
    let id = stable_id(&sandbox, "claude", "nowhere");
    // `list --json` looks up tmux panes; only `send` itself must not call tmux.
    for path in fs::read_dir(sandbox.root.path().join("tmux-log")).unwrap() {
        let path = path.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "txt") {
            fs::remove_file(path).unwrap();
        }
    }
    let output = sandbox
        .berth()
        .args(["send", &id, "hello"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("not running in a tmux pane"), "{error}");
    assert!(recorded(&sandbox.root.path().join("tmux-log"), "txt").is_empty());
}

#[test]
fn send_rejects_an_unknown_session_id() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let output = sandbox
        .berth()
        .args(["send", "zzzzzz", "hello"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no session with ID"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn send_refuses_a_waiting_session_unless_forced() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.hook("codex", "dialog", "UserPromptSubmit", None);
    sandbox.hook("codex", "dialog", "PermissionRequest", None);
    let id = stable_id(&sandbox, "codex", "dialog");
    let log = sandbox.root.path().join("tmux-log");
    for args in [
        vec!["send", &id, "yes"],
        vec!["send", "--wait", "--timeout", "1s", &id, "yes"],
    ] {
        let output = sandbox.berth().args(&args).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("is waiting on a permission prompt or a question"),
            "{stderr}"
        );
        assert!(stderr.contains("--force"), "{stderr}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
    assert!(recorded(&log, "send").is_empty());
    success(sandbox.berth().args(["send", "--force", &id, "yes"]));
    assert_eq!(
        recorded(&log, "send"),
        vec!["codex\nqueue\n--thread\ndialog\n--message\nyes".to_string()]
    );
}

/// Exit code, stdout word, and stderr of `agent-berth wait`.
fn wait(sandbox: &Sandbox, args: &[&str]) -> (Option<i32>, String, String) {
    let output = sandbox.berth().arg("wait").args(args).output().unwrap();
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).trim().to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

#[test]
fn wait_reports_turn_ends_blocks_and_exits_with_distinct_codes() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let pid = Some(std::process::id());
    sandbox.hook("claude", "turns", "UserPromptSubmit", pid);
    let id = stable_id(&sandbox, "claude", "turns");
    let (code, word, _) = wait(&sandbox, &[&id, "--timeout", "1s"]);
    assert_eq!((code, word.as_str()), (Some(4), "timeout"));

    sandbox.hook("claude", "turns", "Stop", pid);
    let sessions = sandbox.sessions(false);
    assert_eq!(sessions[0]["turns_started"], 1, "{sessions:?}");
    assert_eq!(sessions[0]["turns_ended"], 1, "{sessions:?}");
    // The turn ended before this wait started, so only a baseline sees it.
    let (code, word, err) = wait(&sandbox, &[&id, "--after", "0"]);
    assert_eq!((code, word.as_str()), (Some(0), "done"), "{err}");
    assert!(err.contains("turns_ended 1"), "{err}");
    let (code, word, _) = wait(&sandbox, &[&id, "--timeout", "1s"]);
    assert_eq!((code, word.as_str()), (Some(4), "timeout"));

    sandbox.hook("claude", "turns", "PermissionRequest", pid);
    let (code, word, _) = wait(&sandbox, &[&id]);
    assert_eq!((code, word.as_str()), (Some(2), "waiting"));

    sandbox.hook("claude", "turns", "SessionEnd", pid);
    let (code, word, err) = wait(&sandbox, &[&id]);
    assert_eq!((code, word.as_str()), (Some(3), "gone"), "{err}");

    let (code, word, err) = wait(&sandbox, &["zzzzzz"]);
    assert_eq!((code, word.as_str()), (Some(1), ""));
    assert!(err.contains("no session with ID"), "{err}");
}

#[test]
fn send_wait_blocks_until_the_turn_it_starts_ends() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let pid = Some(std::process::id());
    for event in ["UserPromptSubmit", "Stop"] {
        sandbox.hook("codex", "wait-target", event, pid);
    }
    let id = stable_id(&sandbox, "codex", "wait-target");
    let output = success(sandbox.berth().args(["send", &id, "first"]));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "sent to codex wait-target (turns_ended 1)"
    );

    let child = sandbox
        .berth()
        .args(["send", "--wait", "--timeout", "15s", &id, "second"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // The agent takes the message, which `send` records after reading its
    // baseline, and ends the turn while `send` polls.
    let log = sandbox.root.path().join("tmux-log");
    let deadline = Instant::now() + Duration::from_secs(10);
    while recorded(&log, "send").len() < 2 {
        assert!(Instant::now() < deadline, "second send never reached codex");
        std::thread::sleep(Duration::from_millis(20));
    }
    sandbox.hook("codex", "wait-target", "UserPromptSubmit", pid);
    sandbox.hook("codex", "wait-target", "Stop", pid);
    let output = support::finish(child);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "done");
    assert!(
        stderr.contains("sent to codex wait-target (turns_ended 1)"),
        "{stderr}"
    );
    assert!(stderr.contains("turns_ended 2"), "{stderr}");
}

fn extend_path(sandbox: &mut Sandbox) {
    let mut paths = vec![sandbox.root.path().join("bin")];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    sandbox
        .env
        .insert("PATH".into(), std::env::join_paths(paths).unwrap());
}

#[test]
fn tui_tmux_creates_window_when_no_pane_runs_the_tui() {
    let mut sandbox = Sandbox::new();
    extend_path(&mut sandbox);
    sandbox.start();
    let mut agent = sandbox.spawn_agent();
    let pid = agent.id();
    sandbox.env.insert(
        "FIXTURE_TMUX_PANES".into(),
        format!(
            "%1\t{pid}\tagents\t0\tshell\t{}",
            sandbox.project().display()
        )
        .into(),
    );
    success(sandbox.berth().args(["tui", "--tmux"]));
    let logs: Vec<String> = fs::read_dir(sandbox.root.path().join("tmux-log"))
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    let joined = logs.join("\n---\n");
    assert!(joined.contains("list-panes\n-a"), "{joined}");
    let new_window = format!(
        "new-window\n-P\n-F\n#{{pane_id}}\n-e\nAGENT_BERTH_SOCK={}\n-e\nAGENT_BERTH_TMUX_CONFIG={}\n-e\nAGENT_BERTH_TMUX_SOCKET={}\n-n\nberth\n-c\n{}\n--\n{}\ntui",
        sandbox.endpoint,
        sandbox.root.path().join("tmux.conf").display(),
        sandbox.namespace,
        sandbox.project().display(),
        support::berth_bin().display(),
    );
    assert!(joined.contains(&new_window), "{joined}");
    assert!(joined.contains("attach\n-t\n=agents"), "{joined}");
    let _ = agent.kill();
    let _ = agent.wait();
}

#[test]
fn tui_tmux_attaches_to_pane_already_running_the_tui() {
    let mut sandbox = Sandbox::new();
    extend_path(&mut sandbox);
    sandbox.start();
    // A live process named agent-berth: notify blocks reading its stdin until
    // the pipe closes, so holding the write end keeps it alive.
    let mut tui = sandbox
        .berth()
        .args(["notify", "--provider", "pi"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = tui.id();
    sandbox.env.insert(
        "FIXTURE_TMUX_PANES".into(),
        format!(
            "%9\t{pid}\tagents\t1\tberth\t{}",
            sandbox.project().display()
        )
        .into(),
    );
    sandbox
        .env
        .insert("TMUX".into(), "/tmp/tmux/default,1,0".into());
    success(sandbox.berth().args(["tui", "--tmux"]));
    let logs: Vec<String> = fs::read_dir(sandbox.root.path().join("tmux-log"))
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    let joined = logs.join("\n---\n");
    assert!(!joined.contains("new-window"), "{joined}");
    assert!(joined.contains("switch-client\n-t\n=agents"), "{joined}");
    assert!(joined.contains("select-window\n-t\n=agents:1"), "{joined}");
    assert!(joined.contains("select-pane\n-t\n%9"), "{joined}");
    let _ = tui.kill();
    let _ = tui.wait();
}

#[test]
fn tui_tmux_switches_when_only_tmux_pane_is_set() {
    let mut sandbox = Sandbox::new();
    extend_path(&mut sandbox);
    sandbox.start();
    let mut tui = sandbox
        .berth()
        .args(["notify", "--provider", "pi"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = tui.id();
    sandbox.env.insert(
        "FIXTURE_TMUX_PANES".into(),
        format!(
            "%9\t{pid}\tagents\t1\tberth\t{}",
            sandbox.project().display()
        )
        .into(),
    );
    // psmux exports TMUX_PANE but not TMUX to the children of run-shell.
    sandbox.env.insert("TMUX_PANE".into(), "%4".into());
    success(sandbox.berth().args(["tui", "--tmux"]));
    let logs: Vec<String> = fs::read_dir(sandbox.root.path().join("tmux-log"))
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    let joined = logs.join("\n---\n");
    assert!(joined.contains("switch-client\n-t\n=agents"), "{joined}");
    assert!(!joined.contains("attach\n-t"), "{joined}");
    let _ = tui.kill();
    let _ = tui.wait();
}

#[test]
fn tui_tmux_switches_when_a_client_is_attached_without_tmux_env() {
    let mut sandbox = Sandbox::new();
    extend_path(&mut sandbox);
    sandbox.start();
    let mut tui = sandbox
        .berth()
        .args(["notify", "--provider", "pi"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = tui.id();
    sandbox.env.insert(
        "FIXTURE_TMUX_PANES".into(),
        format!(
            "%9\t{pid}\tagents\t1\tberth\t{}",
            sandbox.project().display()
        )
        .into(),
    );
    // psmux runs the children of run-shell with neither TMUX nor TMUX_PANE
    // set, so the attached client is what marks a key binding as coming from
    // tmux.
    sandbox.env.insert(
        "FIXTURE_TMUX_CLIENTS".into(),
        "/dev/pts/1: agents: berth [120x29] (utf8)\n".into(),
    );
    success(sandbox.berth().args(["tui", "--tmux"]));
    let logs: Vec<String> = fs::read_dir(sandbox.root.path().join("tmux-log"))
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    let joined = logs.join("\n---\n");
    assert!(joined.contains("switch-client\n-t\n=agents"), "{joined}");
    assert!(!joined.contains("attach\n-t"), "{joined}");
    let _ = tui.kill();
    let _ = tui.wait();
}

struct RealTmux<'a> {
    sandbox: &'a Sandbox,
    executable: PathBuf,
}

impl RealTmux<'_> {
    fn command(&self) -> std::process::Command {
        let mut command = self.sandbox.command(&self.executable);
        command
            .args(["-L", &self.sandbox.namespace])
            .arg("-f")
            .arg(self.sandbox.root.path().join("tmux.conf"));
        command
    }
}

impl Drop for RealTmux<'_> {
    fn drop(&mut self) {
        let mut command = self.command();
        command
            .arg("kill-server")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if let Ok(mut child) = command.spawn() {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        if !status.success() {
                            eprintln!(
                                "tmux cleanup failed for {}: {status}",
                                self.sandbox.namespace
                            );
                        }
                        break;
                    }
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(25))
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        eprintln!("tmux cleanup did not finish for {}", self.sandbox.namespace);
                        break;
                    }
                }
            }
        }
    }
}

#[test]
#[ignore = "requires real tmux/psmux; uses a disposable namespace and no model calls"]
fn real_tmux_resume_inherits_isolated_environment() {
    let original_path = std::env::var_os("PATH").unwrap();
    let executable = std::env::split_paths(&original_path)
        .map(|dir| dir.join(format!("tmux{}", std::env::consts::EXE_SUFFIX)))
        .find(|path| path.is_file())
        .expect("tmux/psmux must be installed");
    let mut sandbox = Sandbox::new();
    fs::remove_file(
        sandbox
            .root
            .path()
            .join("bin")
            .join(format!("tmux{}", std::env::consts::EXE_SUFFIX)),
    )
    .unwrap();
    let mut paths = vec![sandbox.root.path().join("bin")];
    paths.extend(std::env::split_paths(&original_path));
    sandbox
        .env
        .insert("PATH".into(), std::env::join_paths(paths).unwrap());
    let shell_config = if cfg!(windows) {
        "set -g default-shell powershell.exe\nset -g default-command 'powershell.exe -NoLogo -NoProfile'\n"
    } else {
        "set -g default-shell /bin/sh\nset -g default-command /bin/sh\n"
    };
    fs::write(sandbox.root.path().join("tmux.conf"), shell_config).unwrap();
    let mut neighbor = Sandbox::new();
    neighbor.env.insert(
        "PATH".into(),
        sandbox.env[std::ffi::OsStr::new("PATH")].clone(),
    );
    neighbor.env.insert(
        "PSMUX_DATA_DIR".into(),
        sandbox.env[std::ffi::OsStr::new("PSMUX_DATA_DIR")].clone(),
    );
    fs::write(neighbor.root.path().join("tmux.conf"), shell_config).unwrap();
    let neighbor_tmux = RealTmux {
        sandbox: &neighbor,
        executable: executable.clone(),
    };
    success(
        neighbor_tmux
            .command()
            .args(["new-session", "-d", "-s", "sentinel"]),
    );
    sandbox.start();
    sandbox.notify(
        "pi",
        json!({
            "id": "fixture", "cwd": sandbox.project(), "status": {"resume-session": "busy"},
            "cmdline": [sandbox.fixture_agent(), "--resume", "resume-session"],
        }),
    );
    let tmux = RealTmux {
        sandbox: &sandbox,
        executable,
    };
    success(sandbox.berth().arg("resume"));
    let report_path = sandbox.root.path().join("agent-report.txt");
    let deadline = Instant::now() + Duration::from_secs(15);
    while !report_path.is_file() {
        assert!(
            Instant::now() < deadline,
            "resumed agent did not write its report"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let report = fs::read_to_string(report_path).unwrap();
    assert_eq!(
        report,
        format!(
            "--resume\nresume-session\n{}\n{}\n{}",
            sandbox.project().display(),
            sandbox.endpoint,
            sandbox.root.path().join("state").display()
        )
    );
    let panes = success(
        tmux.command()
            .args(["list-panes", "-a", "-F", "#{session_name}"]),
    );
    assert!(!panes.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&panes.stdout)
            .lines()
            .all(|name| name == "project")
    );
    drop(tmux);
    success(
        neighbor_tmux
            .command()
            .args(["has-session", "-t", "=sentinel"]),
    );
}

#[test]
#[ignore = "requires real tmux/psmux; uses a disposable namespace and no model calls"]
fn real_tmux_attach_resolves_agent_pane() {
    let original_path = std::env::var_os("PATH").unwrap();
    let executable = std::env::split_paths(&original_path)
        .map(|dir| dir.join(format!("tmux{}", std::env::consts::EXE_SUFFIX)))
        .find(|path| path.is_file())
        .expect("tmux/psmux must be installed");
    let mut sandbox = Sandbox::new();
    fs::remove_file(
        sandbox
            .root
            .path()
            .join("bin")
            .join(format!("tmux{}", std::env::consts::EXE_SUFFIX)),
    )
    .unwrap();
    let mut paths = vec![sandbox.root.path().join("bin")];
    paths.extend(std::env::split_paths(&original_path));
    sandbox
        .env
        .insert("PATH".into(), std::env::join_paths(paths).unwrap());
    let shell_config = if cfg!(windows) {
        "set -g default-shell powershell.exe\nset -g default-command 'powershell.exe -NoLogo -NoProfile'\n"
    } else {
        "set -g default-shell /bin/sh\nset -g default-command /bin/sh\n"
    };
    fs::write(sandbox.root.path().join("tmux.conf"), shell_config).unwrap();
    sandbox.start();

    let pid_file = sandbox.root.path().join("agent.pid");
    let script = sandbox.root.path().join(if cfg!(windows) {
        "agent.ps1"
    } else {
        "agent.sh"
    });
    if cfg!(windows) {
        fs::write(
            &script,
            format!(
                "$PID | Set-Content -Path '{}'\nStart-Sleep -Seconds 300\n",
                pid_file.display()
            ),
        )
        .unwrap();
    } else {
        fs::write(
            &script,
            format!("echo $$ > '{}'\nsleep 300\n", pid_file.display()),
        )
        .unwrap();
    }
    let command: Vec<String> = if cfg!(windows) {
        [
            "cmd.exe",
            "/c",
            "powershell.exe",
            "-NoLogo",
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            script.to_str().unwrap(),
        ]
        .iter()
        .map(|arg| arg.to_string())
        .collect()
    } else {
        vec!["sh".to_string(), script.display().to_string()]
    };

    let project = sandbox.project();
    let tmux = RealTmux {
        sandbox: &sandbox,
        executable,
    };
    success(tmux.command().args(["new-session", "-d", "-s", "agents"]));
    let mut new_window = tmux.command();
    new_window
        .arg("new-window")
        .arg("-t")
        .arg("=agents")
        .arg("-n")
        .arg("agent")
        .arg("-c")
        .arg(&project)
        .arg("--");
    for arg in &command {
        new_window.arg(arg);
    }
    success(&mut new_window);

    let deadline = Instant::now() + Duration::from_secs(15);
    while !pid_file.is_file() {
        assert!(
            Instant::now() < deadline,
            "pane command did not write its pid"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let pid: u32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    sandbox.notify(
        "pi",
        json!({
            "id": pid.to_string(),
            "cwd": project,
            "status": {"real": "busy"},
            "titles": {"real": "real-attach"},
        }),
    );

    let output = success(sandbox.berth().args(["attach", "--dry-run"]));
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("real-attach"), "{text}");
    assert!(text.contains("project"), "{text}");
    drop(tmux);
}

fn install_recorder(sandbox: &mut Sandbox, provider: &str) -> PathBuf {
    let hook_paths = match provider {
        "claude" => vec!["claude/settings.json".to_string()],
        "codex" => vec!["codex/hooks.json".to_string()],
        "grok" => vec!["grok/hooks/agent-berth.json".to_string()],
        "opencode" => {
            let v2 = "config/opencode/plugins/agent-berth-v2/index.js";
            if sandbox.root.path().join(v2).is_file() {
                vec![
                    v2.to_string(),
                    "config/opencode/plugins/agent-berth-v2/tui.js".to_string(),
                ]
            } else {
                vec!["config/opencode/plugins/agent-berth.js".to_string()]
            }
        }
        "pi" => vec!["pi/extensions/agent-berth.ts".to_string()],
        _ => unreachable!(),
    };

    let recorder = sandbox
        .root
        .path()
        .join("bin")
        .join(format!("hook-recorder{}", std::env::consts::EXE_SUFFIX));
    let binary = support::berth_bin().display().to_string();
    let recorder_str = recorder.display().to_string();
    let mut replaced_any = false;
    for relative in hook_paths {
        let hook_path = sandbox.root.path().join(relative);
        let Ok(contents) = fs::read_to_string(&hook_path) else {
            continue;
        };
        let mut replaced = None;
        for (from, to) in [
            (binary.clone(), recorder_str.clone()),
            (
                binary.replace('\\', "\\\\"),
                recorder_str.replace('\\', "\\\\"),
            ),
            (binary.replace('\\', "/"), recorder_str.replace('\\', "/")),
        ] {
            if contents.contains(&from) {
                replaced = Some(contents.replace(&from, &to));
                break;
            }
        }
        let Some(contents) = replaced else {
            continue;
        };
        fs::write(hook_path, contents).unwrap();
        replaced_any = true;
    }
    assert!(replaced_any, "recorder was not installed");
    sandbox
        .env
        .insert("FIXTURE_BERTH_BIN".into(), support::berth_bin().into());
    recorder
}

#[test]
fn recording_hook_forwards_payload_and_observes_session() {
    let mut sandbox = Sandbox::new();
    success(sandbox.berth().args(["setup", "--no-service"]));
    let recorder = install_recorder(&mut sandbox, "codex");
    sandbox.start();
    let payload = json!({"session_id": "recorded", "hook_event_name": "UserPromptSubmit", "cwd": sandbox.project()});
    let mut child = sandbox
        .command(recorder)
        .args(["notify", "--provider", "codex"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    serde_json::to_writer(child.stdin.take().unwrap(), &payload).unwrap();
    assert!(support::finish(child).status.success());
    // The recorder's `list --json` also logs its tmux pane lookup here.
    let records: Vec<_> = fs::read_dir(sandbox.root.path().join("tmux-log"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_none_or(|ext| ext != "txt"))
        .collect();
    assert_eq!(records.len(), 2);
    let recorded = fs::read(
        records
            .iter()
            .find(|path| path.extension().unwrap() == "payload")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&recorded).unwrap(), payload);
    let sessions = fs::read(
        records
            .iter()
            .find(|path| path.extension().unwrap() == "sessions")
            .unwrap(),
    )
    .unwrap();
    let sessions: Vec<Value> = serde_json::from_slice(&sessions).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["session_id"], "recorded");
}

const TEST_PROMPT: &str = "Reply with exactly OK. Do not use tools.";

/// OpenCode 2 talks to a managed background service on a fixed port, which
/// collides with any other opencode 2 service on the machine. --standalone
/// gives the sandboxed run a private server instead.
fn opencode_standalone(sandbox: &Sandbox, provider: &str) -> bool {
    provider == "opencode"
        && sandbox
            .root
            .path()
            .join("config/opencode/plugins/agent-berth-v2/index.js")
            .is_file()
}

fn headless_args(provider: &str, prompt: &str) -> Vec<String> {
    match provider {
        "claude" => vec![
            "-p".into(),
            prompt.into(),
            "--output-format".into(),
            "json".into(),
        ],
        "codex" => vec![
            "exec".into(),
            "--json".into(),
            "--skip-git-repo-check".into(),
            "--dangerously-bypass-hook-trust".into(),
            prompt.into(),
        ],
        "grok" => vec![
            "--single".into(),
            prompt.into(),
            "--output-format".into(),
            "json".into(),
        ],
        "opencode" => vec![
            "run".into(),
            "--format".into(),
            "json".into(),
            prompt.into(),
        ],
        "pi" => vec![
            "--print".into(),
            "--mode".into(),
            "json".into(),
            prompt.into(),
        ],
        _ => unreachable!(),
    }
}

#[test]
#[ignore = "requires AGENT_BERTH_TEST_CLIENT and credentials; makes a real model call"]
fn live_client_emits_hooks_and_reaches_berth() {
    let provider = std::env::var("AGENT_BERTH_TEST_CLIENT")
        .expect("set AGENT_BERTH_TEST_CLIENT to claude, codex, grok, opencode, or pi");
    assert!(["claude", "codex", "grok", "opencode", "pi"].contains(&provider.as_str()));
    let original_path = std::env::var_os("PATH").unwrap();
    let executable =
        client_executable(&provider, &original_path).expect("selected client must be installed");
    let mut sandbox = Sandbox::new();
    // Version detection has to see the real client. The sandbox fixture
    // shadows `opencode` and does not print a version.
    reveal_real_client(&mut sandbox, &provider, &original_path);
    success(sandbox.berth().args(["setup", "--no-service"]));
    let plugin = matches!(provider.as_str(), "opencode" | "pi");
    if !plugin {
        install_recorder(&mut sandbox, &provider);
    }
    sandbox.start();

    let mut command = client_command(&sandbox, &executable);
    for key in [
        "ANTHROPIC_API_KEY",
        "CODEX_API_KEY",
        "OPENAI_API_KEY",
        "XAI_API_KEY",
        "GROK_API_KEY",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command.args(headless_args(&provider, TEST_PROMPT));
    if let Ok(model) = std::env::var("AGENT_BERTH_TEST_MODEL") {
        command.args(["--model", &model]);
    }
    if opencode_standalone(&sandbox, &provider) {
        command.arg("--standalone");
    }
    let stdout = fs::File::create(sandbox.root.path().join("client.stdout")).unwrap();
    let stderr = fs::File::create(sandbox.root.path().join("client.stderr")).unwrap();
    let output = support::finish_timeout(
        command
            .stdin(std::process::Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .unwrap(),
        Duration::from_secs(120),
    );
    assert!(
        output.status.success(),
        "client failed; see client.stderr in the retained artifacts"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let observed = if plugin {
            sandbox.request(json!({"op": "list_stored"}))["sessions"]
                .as_array()
                .is_some_and(|sessions| {
                    sessions
                        .iter()
                        .any(|session| session["provider"] == provider)
                })
        } else {
            fs::read_dir(sandbox.root.path().join("tmux-log"))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry
                        .path()
                        .extension()
                        .is_some_and(|ext| ext == "sessions")
                })
                .filter_map(|entry| fs::read(entry.path()).ok())
                .filter_map(|bytes| serde_json::from_slice::<Vec<Value>>(&bytes).ok())
                .any(|sessions| {
                    sessions
                        .iter()
                        .any(|session| session["provider"] == provider)
                })
        };
        if observed {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no client-generated session reached the berth; inspect recorded payloads"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn configure_mock_provider(sandbox: &mut Sandbox, provider: &str, mock: &MockLlm) {
    match provider {
        "claude" => {
            sandbox
                .env
                .insert("ANTHROPIC_BASE_URL".into(), mock.url().into());
            sandbox
                .env
                .insert("ANTHROPIC_AUTH_TOKEN".into(), "mock".into());
            sandbox
                .env
                .insert("ANTHROPIC_MODEL".into(), "mock-model".into());
            sandbox.env.insert(
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(),
                "1".into(),
            );
            let claude_json = json!({
                "hasCompletedOnboarding": true,
                "projects": {
                    sandbox.project().to_str().unwrap(): {"hasTrustDialogAccepted": true},
                },
            });
            fs::write(
                sandbox.root.path().join("home/.claude.json"),
                claude_json.to_string(),
            )
            .unwrap();
        }
        "codex" => {
            let config = format!(
                "model = \"mock-model\"\nmodel_provider = \"mock\"\n\n[model_providers.mock]\nname = \"Mock\"\nbase_url = \"{}/v1\"\nwire_api = \"responses\"\nenv_key = \"MOCK_LLM_API_KEY\"\n",
                mock.url()
            );
            fs::write(sandbox.root.path().join("codex/config.toml"), config).unwrap();
            sandbox.env.insert("MOCK_LLM_API_KEY".into(), "mock".into());
        }
        "grok" => {
            for (key, value) in [
                ("GROK_XAI_API_BASE_URL", format!("{}/v1", mock.url())),
                ("GROK_MODELS_BASE_URL", format!("{}/v1", mock.url())),
                ("GROK_MODELS_LIST_URL", format!("{}/v1/models", mock.url())),
                ("XAI_API_KEY", "mock".to_string()),
                ("GROK_CODE_XAI_API_KEY", "mock".to_string()),
                ("GROK_DEFAULT_MODEL", "mock-model".to_string()),
                ("GROK_TELEMETRY_ENABLED", "0".to_string()),
                ("GROK_DISABLE_AUTOUPDATER", "1".to_string()),
            ] {
                sandbox.env.insert(key.into(), value.into());
            }
        }
        "opencode" => {
            let config = json!({
                "$schema": "https://opencode.ai/config.json",
                "model": "mock/mock-model",
                "provider": {
                    "mock": {
                        "npm": "@ai-sdk/openai-compatible",
                        "name": "Mock",
                        "options": {"baseURL": format!("{}/v1", mock.url()), "apiKey": "mock"},
                        "models": {"mock-model": {"name": "Mock Model"}},
                    },
                },
            });
            let path = sandbox.root.path().join("config/opencode/opencode.json");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, config.to_string()).unwrap();
        }
        "pi" => {
            let models = json!({
                "providers": {
                    "mock": {
                        "baseUrl": format!("{}/v1", mock.url()),
                        "apiKey": "mock",
                        "api": "openai-completions",
                        "models": [{
                            "id": "mock-model",
                            "name": "Mock Model",
                            "reasoning": false,
                            "input": ["text"],
                            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                            "contextWindow": 128000,
                            "maxTokens": 4096,
                        }],
                    },
                },
            });
            fs::write(
                sandbox.root.path().join("pi/models.json"),
                models.to_string(),
            )
            .unwrap();
        }
        _ => unreachable!(),
    }
}

#[test]
#[ignore = "requires AGENT_BERTH_TEST_CLIENT and the installed client; calls a local mock LLM only"]
fn mock_llm_client_completes_and_reports_terminal_state() {
    let provider = std::env::var("AGENT_BERTH_TEST_CLIENT")
        .expect("set AGENT_BERTH_TEST_CLIENT to claude, codex, grok, opencode, or pi");
    assert!(["claude", "codex", "grok", "opencode", "pi"].contains(&provider.as_str()));
    let original_path = std::env::var_os("PATH").unwrap();
    let executable =
        client_executable(&provider, &original_path).expect("selected client must be installed");
    let mut sandbox = Sandbox::new();
    reveal_real_client(&mut sandbox, &provider, &original_path);
    success(sandbox.berth().args(["setup", "--no-service"]));
    let plugin = matches!(provider.as_str(), "opencode" | "pi");
    if !plugin {
        install_recorder(&mut sandbox, &provider);
    }
    // Keep the conversation open briefly so async hooks and plugin heartbeats
    // flush before the client exits.
    let mock = MockLlm::start_with_delay(if plugin {
        Duration::from_secs(3)
    } else {
        Duration::from_secs(2)
    });
    configure_mock_provider(&mut sandbox, &provider, &mock);
    sandbox.start();

    let mut command = client_command(&sandbox, &executable);
    command.args(headless_args(&provider, TEST_PROMPT));
    if opencode_standalone(&sandbox, &provider) {
        command.arg("--standalone");
    }
    match provider.as_str() {
        "claude" => {
            // --debug keeps hook execution logs in the retained artifacts.
            command.arg("--debug");
        }
        "grok" => {
            command.args(["--model", "mock-model"]);
        }
        "opencode" | "pi" => {
            command.args(["--model", "mock/mock-model"]);
        }
        _ => {}
    }
    let stdout = fs::File::create(sandbox.root.path().join("client.stdout")).unwrap();
    let stderr = fs::File::create(sandbox.root.path().join("client.stderr")).unwrap();
    let output = support::finish_timeout(
        command
            .stdin(std::process::Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .unwrap(),
        // opencode downloads its provider package into the fresh sandbox cache
        // on every run, which can take over a minute on a slow network.
        Duration::from_secs(240),
    );
    assert!(
        output.status.success(),
        "client failed; see client.stderr in the retained artifacts"
    );
    assert!(
        mock.completions() > 0,
        "client made no completion request to the mock LLM; requests: {:?}",
        mock.requests()
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let observed = if plugin {
            sandbox.request(json!({"op": "list_stored"}))["sessions"]
                .as_array()
                .is_some_and(|sessions| {
                    sessions
                        .iter()
                        .any(|session| session["provider"] == provider)
                })
        } else {
            fs::read_dir(sandbox.root.path().join("tmux-log"))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry
                        .path()
                        .extension()
                        .is_some_and(|ext| ext == "sessions")
                })
                .filter_map(|entry| fs::read(entry.path()).ok())
                .filter_map(|bytes| serde_json::from_slice::<Vec<Value>>(&bytes).ok())
                .any(|sessions| {
                    sessions
                        .iter()
                        .any(|session| session["provider"] == provider)
                })
        };
        if observed {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no client-generated session reached the berth; inspect recorded payloads"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // The mock ends the conversation on the first response, so the terminal
    // state is deterministic: hook clients send SessionEnd, and plugin client
    // snapshots go idle or leave the active list once the process exits.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let settled = if plugin {
            sandbox
                .sessions(false)
                .iter()
                .filter(|session| session["provider"] == provider)
                .all(|session| session["status"] == "idle")
                && sandbox.request(json!({"op": "list_stored"}))["sessions"]
                    .as_array()
                    .is_some_and(|sessions| {
                        sessions
                            .iter()
                            .filter(|session| session["provider"] == provider)
                            .all(|session| session["status"] == "idle")
                    })
        } else {
            // claude does not emit SessionEnd in print mode; its terminal hook
            // is Stop. codex and grok emit SessionEnd on exit.
            let terminal_hook = if provider == "claude" {
                "Stop"
            } else {
                "SessionEnd"
            };
            let ended = fs::read_dir(sandbox.root.path().join("tmux-log"))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "payload"))
                .filter_map(|entry| fs::read_to_string(entry.path()).ok())
                .any(|payload| payload.contains(terminal_hook));
            ended
                && !sandbox
                    .sessions(false)
                    .iter()
                    .any(|session| session["provider"] == provider)
        };
        if settled {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "client session did not reach its terminal state: {:?}",
            sandbox.sessions(false)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(not(windows))]
mod herdr_host {
    use super::*;

    fn herdr_terminals(pid: u32, cwd: &Path) -> String {
        json!([{
            "address": "t9", "state": "live", "pid": pid,
            "cwd": cwd, "title": "agent", "name": null,
            "foreground": {"cwd": cwd, "name": "test-agent", "pid": pid},
        }])
        .to_string()
    }

    fn claude_herdr_session(sandbox: &mut Sandbox) -> (Agent, String) {
        sandbox.install_herdr();
        let agent = sandbox.spawn_agent();
        let pid = agent.id();
        sandbox.set_herdr_terminals(herdr_terminals(pid, &sandbox.project()));
        sandbox.notify(
            "claude",
            json!({
                "session_id": "herdr-target", "hook_event_name": "UserPromptSubmit",
                "pid": pid, "cwd": sandbox.project(),
            }),
        );
        let id = stable_id(sandbox, "claude", "herdr-target");
        (agent, id)
    }

    fn hc_logs(sandbox: &Sandbox) -> Vec<String> {
        recorded(&sandbox.root.path().join("tmux-log"), "txt")
            .into_iter()
            .filter(|log| !log.contains("list-panes"))
            .collect()
    }

    #[test]
    fn new_spawns_a_herdr_terminal_with_the_delegator_env() {
        let mut sandbox = Sandbox::new();
        sandbox.install_herdr();
        sandbox.start();
        let output = success(sandbox.berth().env("AGENT_BERTH_HOST", "herdr").args([
            "new",
            "--delegator",
            "claude-parent",
            "test-agent",
        ]));
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "t9");
        let logs = hc_logs(&sandbox);
        let run = logs
            .iter()
            .find(|log| log.starts_with("run\n"))
            .unwrap_or_else(|| panic!("no hc run recorded: {logs:?}"));
        assert!(run.contains("--bg\n--json\n--no-parent\n--no-notify\n--cwd"));
        assert!(run.contains("--name\ntest-agent\n--\nenv\n"));
        assert!(run.contains("AGENT_BERTH_DELEGATOR=claude-parent"));
        assert!(run.ends_with("test-agent"));
    }

    #[test]
    fn new_refuses_herdr_without_the_binary() {
        let mut sandbox = Sandbox::new();
        sandbox.start();
        let output = sandbox
            .berth()
            .env("AGENT_BERTH_HOST", "herdr")
            .args(["new", "test-agent"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("herdr-core is required to start an agent"),
            "{stderr}"
        );
    }

    #[test]
    fn send_types_into_the_herdr_terminal() {
        let mut sandbox = Sandbox::new();
        sandbox.start();
        let (mut agent, id) = claude_herdr_session(&mut sandbox);
        success(sandbox.berth().args(["send", &id, "hello herdr"]));
        let logs = hc_logs(&sandbox);
        assert!(
            logs.iter().any(|log| log == "send\nt9\n--\nhello herdr"),
            "{logs:?}"
        );
        assert!(!logs.iter().any(|log| log.contains("send-keys")));
        let _ = agent.kill();
        let _ = agent.wait();
    }

    #[test]
    fn stop_kills_the_herdr_terminal() {
        let mut sandbox = Sandbox::new();
        sandbox.start();
        let (mut agent, id) = claude_herdr_session(&mut sandbox);
        let output = success(sandbox.berth().args(["stop", "--dry-run", &id]));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            format!("would kill herdr terminal t9 showing claude {id}")
        );
        let output = success(sandbox.berth().args(["stop", &id]));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            format!("killed herdr terminal t9 showing claude {id}")
        );
        assert!(hc_logs(&sandbox).iter().any(|log| log == "kill\nt9"));
        let _ = agent.kill();
        let _ = agent.wait();
    }

    #[test]
    fn list_json_reports_the_herdr_terminal() {
        let mut sandbox = Sandbox::new();
        sandbox.start();
        let (mut agent, id) = claude_herdr_session(&mut sandbox);
        let output = success(sandbox.berth().args(["list", "--json"]));
        let sessions: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        let session = sessions.iter().find(|session| session["id"] == id).unwrap();
        assert_eq!(session["herdr_terminal"]["id"], "t9");
        assert_eq!(session["herdr_terminal"]["host"], "herdr");
        assert!(session.get("tmux_pane").is_none());
        let _ = agent.kill();
        let _ = agent.wait();
    }

    #[test]
    fn logs_read_the_herdr_terminal() {
        let mut sandbox = Sandbox::new();
        sandbox.start();
        let (mut agent, id) = claude_herdr_session(&mut sandbox);
        sandbox.env.insert(
            "FIXTURE_HERDR_READ".into(),
            "hello from the terminal\n".into(),
        );
        let output = success(sandbox.berth().args(["logs", &id, "--final"]));
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("hello from the terminal"), "{text}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("herdr terminal t9"), "{stderr}");
        let _ = agent.kill();
        let _ = agent.wait();
    }

    #[test]
    fn resume_spawns_a_herdr_terminal_and_revives_on_report() {
        let mut sandbox = Sandbox::new();
        sandbox.start();
        let (mut agent, id) = claude_herdr_session(&mut sandbox);
        success(sandbox.berth().args(["stop", &id]));
        let _ = agent.kill();
        let _ = agent.wait();
        let output = success(
            sandbox
                .berth()
                .env("AGENT_BERTH_HOST", "herdr")
                .args(["resume"]),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "resumed claude herdr-target in herdr terminal t9"
        );
        assert!(
            hc_logs(&sandbox)
                .iter()
                .any(|log| log.starts_with("run\n")
                    && log.ends_with("claude\n--resume\nherdr-target")),
            "{:?}",
            hc_logs(&sandbox)
        );
        // The resumed session stays hidden until it reports busy again.
        let output = success(sandbox.berth().args(["list", "--json"]));
        let sessions: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        assert!(!sessions.iter().any(|session| session["id"] == id));
        let mut agent = sandbox.spawn_agent();
        sandbox.set_herdr_terminals(herdr_terminals(agent.id(), &sandbox.project()));
        sandbox.notify(
            "claude",
            json!({
                "session_id": "herdr-target", "hook_event_name": "UserPromptSubmit",
                "pid": agent.id(), "cwd": sandbox.project(),
            }),
        );
        let output = success(sandbox.berth().args(["list", "--json"]));
        let sessions: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        let session = sessions
            .iter()
            .find(|session| session["id"] == id)
            .expect("resumed session did not revive");
        assert_eq!(session["herdr_terminal"]["id"], "t9");
        let _ = agent.kill();
        let _ = agent.wait();
    }

    #[test]
    fn self_falls_back_to_the_hc_terminal_when_tmux_pane_is_stale() {
        let mut sandbox = Sandbox::new();
        sandbox.start();
        let (mut agent, id) = claude_herdr_session(&mut sandbox);
        let output = success(
            sandbox
                .berth()
                .env("TMUX_PANE", "%99")
                .env("HC_TERMINAL_ID", "t9")
                .args(["self"]),
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), id);
        let _ = agent.kill();
        let _ = agent.wait();
    }

    /// Both hosts show a live session and the environment names the outer
    /// tmux pane: ancestry must pick the inner hc terminal, not the pane id
    /// inherited from the host the core was started from.
    #[cfg(target_os = "linux")]
    #[test]
    fn self_picks_the_innermost_terminal_when_both_hosts_show_sessions() {
        let mut sandbox = Sandbox::new();
        sandbox.install_herdr();
        sandbox.start();
        let me = std::process::id();
        let stat = fs::read_to_string("/proc/self/stat").unwrap();
        let ppid: u32 = stat
            .rsplit(')')
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        // Outer tmux pane rooted at our parent, inner hc terminal at us.
        sandbox.env.insert(
            "FIXTURE_TMUX_PANES".into(),
            format!(
                "%7\t{ppid}\tproject\t0\tshell\t{}",
                sandbox.project().display()
            )
            .into(),
        );
        sandbox.set_herdr_terminals(herdr_terminals(me, &sandbox.project()));
        sandbox.notify(
            "claude",
            json!({
                "session_id": "outer", "hook_event_name": "UserPromptSubmit",
                "pid": ppid, "cwd": sandbox.project(),
            }),
        );
        sandbox.notify(
            "claude",
            json!({
                "session_id": "inner", "hook_event_name": "UserPromptSubmit",
                "pid": me, "cwd": sandbox.project(),
            }),
        );
        let inner = stable_id(&sandbox, "claude", "inner");
        let output = success(
            sandbox
                .berth()
                .env("TMUX_PANE", "%7")
                .env("HC_TERMINAL_ID", "t9")
                .args(["self"]),
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), inner);
    }
}

#[test]
fn persistent_plugin_socket_stays_active_and_detects_eof_immediately() {
    use interprocess::local_socket::Stream;
    use interprocess::local_socket::prelude::*;
    use std::io::{BufRead, BufReader, Write};

    let mut sandbox = Sandbox::new();
    sandbox.start();
    #[cfg(windows)]
    let name = sandbox
        .endpoint
        .clone()
        .to_ns_name::<interprocess::local_socket::GenericNamespaced>()
        .unwrap();
    #[cfg(unix)]
    let name = Path::new(&sandbox.endpoint)
        .to_fs_name::<interprocess::local_socket::GenericFilePath>()
        .unwrap();
    let stream = Stream::connect(name).unwrap();
    let mut reader = BufReader::new(stream);
    let mut send = |req: Value| {
        let mut line = serde_json::to_vec(&req).unwrap();
        line.push(b'\n');
        reader.get_mut().write_all(&line).unwrap();
        reader.get_mut().flush().unwrap();
        let mut reply = String::new();
        reader.read_line(&mut reply).unwrap();
        let resp: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(resp["status"], "ok", "{resp}");
    };

    send(json!({
        "op": "notify",
        "provider": "omp",
        "persistent": true,
        "payload": {
            "id": "p-eof",
            "cwd": sandbox.project(),
            "status": {"s1": "busy"},
            "titles": {"s1": "Persistent session"}
        }
    }));
    let sessions = sandbox.sessions(false);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["status"], "running");
    assert_eq!(sessions[0]["connected"], true);

    // Send a second update over the same persistent socket.
    send(json!({
        "op": "notify",
        "provider": "omp",
        "persistent": true,
        "payload": {
            "id": "p-eof",
            "cwd": sandbox.project(),
            "status": {"s1": "idle"},
            "titles": {"s1": "Persistent session"}
        }
    }));
    let sessions = sandbox.sessions(false);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["status"], "idle");

    // Closing the socket triggers immediate EOF detection on the server.
    drop(reader);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if sandbox.sessions(false).is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "persistent plugin session did not clear on EOF: {:?}",
            sandbox.sessions(false)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let stored = sandbox.request(json!({"op": "list_stored"}));
    assert_eq!(stored["sessions"][0]["exited"], true);
}

#[test]
fn codex_archive_watcher_drops_session_on_file_move() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let uuid = "01a0be39-a601-7e20-bcb1-60122ec3c8c6";
    sandbox.hook("codex", uuid, "UserPromptSubmit", Some(std::process::id()));
    assert_eq!(sandbox.sessions(false).len(), 1);

    let archived = sandbox.root.path().join("codex/archived_sessions");
    fs::create_dir_all(&archived).unwrap();
    // Unparsable content proves filename UUID extraction + dynamic dir watching.
    fs::write(
        archived.join(format!("rollout-2026-09-20T17-50-44-{uuid}.jsonl")),
        "not json",
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if sandbox.sessions(false).is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "archived codex session was not dropped by watcher: {:?}",
            sandbox.sessions(false)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn server_idle_does_not_rewrite_state_db_on_a_timer() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let db_path = sandbox.root.path().join("state/agent-berth/state.redb");
    let before = fs::metadata(&db_path).unwrap();
    let before_mtime = before.modified().unwrap();
    let before_len = before.len();

    // Sleep strictly longer than the removed 5-second heartbeat interval so
    // any periodic timer regression writes state.redb and fails this test.
    std::thread::sleep(Duration::from_millis(6200));

    let after = fs::metadata(&db_path).unwrap();
    assert_eq!(after.modified().unwrap(), before_mtime);
    assert_eq!(after.len(), before_len);
}

#[test]
fn claude_jobs_state_watcher_drops_completed_background_agent() {
    let mut sandbox = Sandbox::new();
    let agents_file = sandbox.root.path().join("claude-agents.json");
    let job_dir = sandbox.root.path().join("claude/jobs/job-1");
    fs::create_dir_all(&job_dir).unwrap();
    fs::write(job_dir.join("state.json"), r#"{"state":"working"}"#).unwrap();
    fs::write(
        &agents_file,
        json!([{"sessionId": "bg-job-1", "kind": "background", "status": "busy", "cwd": sandbox.project()}])
            .to_string(),
    )
    .unwrap();
    sandbox.env.insert(
        "FIXTURE_CLAUDE_AGENTS_FILE".into(),
        agents_file.clone().into(),
    );

    sandbox.start();
    let sessions = sandbox.sessions(false);
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0]["session_id"], "bg-job-1");
    assert_eq!(sessions[0]["status"], "running");

    fs::write(&agents_file, "[]").unwrap();
    fs::write(job_dir.join("state.json"), r#"{"state":"done"}"#).unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if sandbox.sessions(false).is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "completed claude background job was not dropped: {:?}",
            sandbox.sessions(false)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn claude_watcher_captures_changes_during_startup_and_retries_failed_fetch() {
    let mut sandbox = Sandbox::new();
    let agents_file = sandbox.root.path().join("claude-agents.json");
    let started_file = sandbox.root.path().join("claude-started");
    let delay_file = sandbox.root.path().join("claude-delay");
    let fail_file = sandbox.root.path().join("claude-fail-once");
    let job_dir = sandbox.root.path().join("claude/jobs/race-job");
    fs::create_dir_all(&job_dir).unwrap();
    fs::write(job_dir.join("state.json"), r#"{"state":"working"}"#).unwrap();
    fs::write(
        &agents_file,
        json!([{"sessionId": "race-1", "kind": "background", "status": "busy", "cwd": sandbox.project()}])
            .to_string(),
    )
    .unwrap();
    fs::write(&delay_file, "600").unwrap();
    sandbox.env.insert(
        "FIXTURE_CLAUDE_AGENTS_FILE".into(),
        agents_file.clone().into(),
    );
    sandbox.env.insert(
        "FIXTURE_CLAUDE_STARTED_FILE".into(),
        started_file.clone().into(),
    );
    sandbox.env.insert(
        "FIXTURE_CLAUDE_DELAY_ONCE_FILE".into(),
        delay_file.clone().into(),
    );
    sandbox.env.insert(
        "FIXTURE_CLAUDE_FAIL_ONCE_FILE".into(),
        fail_file.clone().into(),
    );

    // Mutate the job state *while* the server's initial discovery subprocess is
    // still running, and also fail the very next fetch once to exercise retry.
    let agents_bg = agents_file.clone();
    let job_bg = job_dir.join("state.json");
    let started_bg = started_file.clone();
    let fail_bg = fail_file.clone();
    let mutator = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !started_bg.exists() {
            assert!(Instant::now() < deadline, "stub claude never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(100));
        fs::write(&fail_bg, "1").unwrap();
        fs::write(&agents_bg, "[]").unwrap();
        fs::write(&job_bg, r#"{"state":"done"}"#).unwrap();
    });

    sandbox.start();
    mutator.join().unwrap();

    // The watcher attached before startup discovery queued the state.json
    // change; its first fetch fails via fail_file, then retries and drops race-1.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if sandbox.sessions(false).is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "startup-window / retry claude update was lost: {:?}",
            sandbox.sessions(false)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn codex_desktop_hook_without_rollout_is_reconciled_automatically() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.notify(
        "codex",
        json!({
            "session_id": "ghost-desktop",
            "hook_event_name": "UserPromptSubmit",
            "originator": "Codex Desktop",
            "cwd": sandbox.project(),
        }),
    );
    assert_eq!(sandbox.sessions(false).len(), 1);

    // Without any filesystem event, debounced hook reconciliation drops the
    // desktop session that has no rollout file.
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if sandbox.sessions(false).is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "codex desktop session without rollout stayed listed: {:?}",
            sandbox.sessions(false)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn codex_desktop_hook_reconciles_under_continuous_hook_traffic() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.notify(
        "codex",
        json!({
            "session_id": "ghost-under-traffic",
            "hook_event_name": "UserPromptSubmit",
            "originator": "Codex Desktop",
            "cwd": sandbox.project(),
        }),
    );
    assert_eq!(sandbox.sessions(false).len(), 1);

    // Continuous hook traffic from Claude and Codex must not postpone Codex's
    // earliest reconciliation deadline.
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        sandbox.hook("claude", "busy-cli", "PreToolUse", Some(std::process::id()));
        sandbox.hook("codex", "real-cli", "PreToolUse", Some(std::process::id()));
        let sessions = sandbox.sessions(false);
        if !sessions
            .iter()
            .any(|s| s["session_id"] == "ghost-under-traffic")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "codex desktop session stayed listed under steady hook traffic: {sessions:?}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[test]
fn list_requests_stay_fast_while_claude_agents_keeps_failing() {
    let mut sandbox = Sandbox::new();
    let count_file = sandbox.root.path().join("claude-count");
    sandbox
        .env
        .insert("FIXTURE_CLAUDE_ALWAYS_FAIL_DELAY_MS".into(), "600".into());
    sandbox.env.insert(
        "FIXTURE_CLAUDE_COUNT_FILE".into(),
        count_file.clone().into(),
    );

    sandbox.start();
    let calls_before = fs::read_to_string(&count_file)
        .unwrap_or_default()
        .lines()
        .count();
    assert!(calls_before >= 1);

    // Five consecutive list requests must return immediately without blocking
    // on the 600ms failing `claude agents --json` subprocess or spawning 5 runs.
    let start = Instant::now();
    for _ in 0..5 {
        let _ = sandbox.sessions(false);
    }
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "5 list requests took {elapsed:?} while claude kept failing"
    );
    let calls_after = fs::read_to_string(&count_file)
        .unwrap_or_default()
        .lines()
        .count();
    assert!(
        calls_after <= calls_before + 1,
        "list requests spawned claude repeatedly: before={calls_before}, after={calls_after}"
    );
}

#[test]
fn reattaching_newly_created_provider_root_runs_discovery() {
    let mut sandbox = Sandbox::new();
    let agents_file = sandbox.root.path().join("claude-agents.json");
    fs::write(&agents_file, "[]").unwrap();
    sandbox.env.insert(
        "FIXTURE_CLAUDE_AGENTS_FILE".into(),
        agents_file.clone().into(),
    );
    // Start with no Claude config dir so Claude begins in fallback mode.
    fs::remove_dir_all(sandbox.root.path().join("claude")).unwrap();
    sandbox.start();
    assert!(sandbox.sessions(false).is_empty());

    // Create the Claude config dir with a session after startup, then send an
    // unrelated Codex hook so `reconcile_watches` attaches the new Claude root.
    let sessions_dir = sandbox.root.path().join("claude/sessions");
    fs::create_dir_all(&sessions_dir).unwrap();
    fs::write(sessions_dir.join("1.json"), "{}").unwrap();
    fs::write(
        &agents_file,
        json!([{
            "sessionId": "late-claude-root",
            "kind": "background",
            "status": "busy",
            "cwd": sandbox.project(),
        }])
        .to_string(),
    )
    .unwrap();
    sandbox.hook(
        "codex",
        "other",
        "UserPromptSubmit",
        Some(std::process::id()),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let sessions = sandbox.sessions(false);
        if sessions
            .iter()
            .any(|s| s["provider"] == "claude" && s["session_id"] == "late-claude-root")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "newly created claude root was not discovered after re-attach: {sessions:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
#[test]
fn server_clean_sigterm_shutdown_persists_heartbeat_and_removes_socket() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.hook("claude", "sigterm-test", "UserPromptSubmit", None);
    sandbox.hook("claude", "sigterm-test", "Stop", None);

    let child = sandbox.server.as_mut().unwrap();
    let pid = child.id() as i32;
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "server did not exit on SIGTERM");
        std::thread::sleep(Duration::from_millis(20));
    };
    sandbox.server = None;
    assert!(status.success(), "server exited abnormally: {status}");
    assert!(!Path::new(&sandbox.endpoint).exists());
    assert!(
        !sandbox
            .root
            .path()
            .join("state/agent-berth/server.pid")
            .exists()
    );

    // Restarting loads the clean-shutdown timestamp into previous_heartbeat_ms
    // so the idle session remains resumable within the idle window.
    sandbox.start();
    let output = success(
        sandbox
            .berth()
            .args(["list", "--json", "--resumable", "--idle", "5m"]),
    );
    let sessions: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        sessions.iter().any(|s| s["session_id"] == "sigterm-test"),
        "{sessions:?}"
    );
}

#[cfg(unix)]
#[test]
fn server_sigterm_exits_cleanly_even_after_socket_is_unlinked() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.hook("claude", "unlinked-sock", "UserPromptSubmit", None);
    sandbox.hook("claude", "unlinked-sock", "Stop", None);

    fs::remove_file(&sandbox.endpoint).unwrap();

    let child = sandbox.server.as_mut().unwrap();
    let pid = child.id() as i32;
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "server hung on SIGTERM after socket was unlinked"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    sandbox.server = None;
    assert!(status.success(), "server exited abnormally: {status}");
    assert!(
        !sandbox
            .root
            .path()
            .join("state/agent-berth/server.pid")
            .exists()
    );

    // Database lock is released and shutdown heartbeat persisted cleanly.
    sandbox.start();
    let output = success(
        sandbox
            .berth()
            .args(["list", "--json", "--resumable", "--idle", "5m"]),
    );
    let sessions: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        sessions.iter().any(|s| s["session_id"] == "unlinked-sock"),
        "{sessions:?}"
    );
}

#[test]
fn watch_wakes_immediately_on_state_changes_and_times_out_cleanly() {
    let mut sandbox = Sandbox::new();
    sandbox.start();

    let initial = sandbox.request(json!({"op": "watch"}));
    assert_eq!(initial["status"], "ok", "{initial}");
    assert_eq!(initial["changed"], false, "{initial}");
    let seq0 = initial["seq"].as_u64().expect("initial watch seq");

    // Timeout returns changed=false cleanly without hanging.
    let timed_out = sandbox.request(json!({
        "op": "watch",
        "since": seq0,
        "timeout_ms": 100
    }));
    assert_eq!(timed_out["status"], "ok", "{timed_out}");
    assert_eq!(timed_out["changed"], false, "{timed_out}");
    assert_eq!(timed_out["seq"].as_u64(), Some(seq0));

    // A state mutation wakes a blocked Watch subscriber immediately.
    let endpoint = sandbox.endpoint.clone();
    let watcher = std::thread::spawn(move || {
        use interprocess::local_socket::Stream;
        use interprocess::local_socket::prelude::*;
        use std::io::{BufRead, BufReader, Write};

        #[cfg(windows)]
        let name = endpoint
            .to_ns_name::<interprocess::local_socket::GenericNamespaced>()
            .unwrap();
        #[cfg(unix)]
        let name = Path::new(&endpoint)
            .to_fs_name::<interprocess::local_socket::GenericFilePath>()
            .unwrap();
        let mut stream = Stream::connect(name).unwrap();
        let req = format!(
            "{}\n",
            json!({"op": "watch", "since": seq0, "timeout_ms": 5000})
        );
        stream.write_all(req.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    });

    std::thread::sleep(Duration::from_millis(60));
    let start = Instant::now();
    sandbox.hook(
        "claude",
        "watch-target",
        "UserPromptSubmit",
        Some(std::process::id()),
    );
    let reply = watcher.join().unwrap();
    let wake_latency = start.elapsed();
    assert_eq!(reply["status"], "ok", "{reply}");
    assert_eq!(reply["changed"], true, "{reply}");
    assert!(
        reply["seq"].as_u64().unwrap() > seq0,
        "expected seq > {seq0}: {reply}"
    );
    assert!(
        wake_latency < Duration::from_secs(1),
        "watch wake took too long: {wake_latency:?}"
    );
}

#[test]
fn wait_wakes_immediately_on_turn_end_and_detects_process_exit() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let mut agent = sandbox.spawn_agent();
    let pid = Some(agent.id());
    sandbox.hook("claude", "fast-wait", "UserPromptSubmit", pid);
    let id = stable_id(&sandbox, "claude", "fast-wait");

    let child = sandbox
        .berth()
        .args(["wait", &id, "--timeout", "10s"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let start = Instant::now();
    sandbox.hook("claude", "fast-wait", "Stop", pid);
    let output = support::finish(child);
    let elapsed = start.elapsed();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "done");
    assert!(
        elapsed < Duration::from_secs(2),
        "wait did not wake promptly: {elapsed:?}"
    );

    // Killing the process without SessionEnd causes wait to report `gone`.
    sandbox.hook("claude", "fast-wait", "UserPromptSubmit", pid);
    let child = sandbox
        .berth()
        .args(["wait", &id, "--timeout", "10s"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let _ = agent.kill();
    let _ = agent.wait();
    let output = support::finish(child);
    assert_eq!(
        output.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "gone");
}

#[test]
fn server_rejects_oversized_ipc_request_and_keeps_serving() {
    use interprocess::local_socket::Stream;
    use interprocess::local_socket::prelude::*;
    use std::io::{BufRead, BufReader, Write};

    let mut sandbox = Sandbox::new();
    sandbox.start();
    #[cfg(windows)]
    let name = sandbox
        .endpoint
        .clone()
        .to_ns_name::<interprocess::local_socket::GenericNamespaced>()
        .unwrap();
    #[cfg(unix)]
    let name = Path::new(&sandbox.endpoint)
        .to_fs_name::<interprocess::local_socket::GenericFilePath>()
        .unwrap();
    let mut stream = Stream::connect(name).unwrap();
    let chunk = vec![b'a'; 64 * 1024];
    for _ in 0..20 {
        if stream.write_all(&chunk).is_err() {
            break;
        }
    }
    let _ = stream.flush();
    let mut reply = String::new();
    let _ = BufReader::new(stream).read_line(&mut reply);
    if !reply.is_empty() {
        let resp: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(resp["status"], "error", "{resp}");
    }

    // Normal IPC requests continue to succeed immediately after the oversized frame.
    let ping = sandbox.request(json!({"op": "ping"}));
    assert_eq!(ping["status"], "ok", "{ping}");
}

#[test]
fn noop_notify_and_memo_do_not_rewrite_state_db() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.notify(
        "omp",
        json!({
            "id": "noop-inst",
            "pid": std::process::id(),
            "cwd": sandbox.project(),
            "status": {"s1": "busy"},
            "titles": {"s1": "Steady"}
        }),
    );
    let id = stable_id(&sandbox, "omp", "s1");
    success(sandbox.berth().args(["memo", &id, "same note"]));

    let db_path = sandbox.root.path().join("state/agent-berth/state.redb");
    let before = fs::metadata(&db_path).unwrap();
    let before_mtime = before.modified().unwrap();
    let before_len = before.len();
    std::thread::sleep(Duration::from_millis(50));

    // Identical plugin snapshot, identical memo, and ignored hook must skip redb writes.
    sandbox.notify(
        "omp",
        json!({
            "id": "noop-inst",
            "pid": std::process::id(),
            "cwd": sandbox.project(),
            "status": {"s1": "busy"},
            "titles": {"s1": "Steady"}
        }),
    );
    success(sandbox.berth().args(["memo", &id, "same note"]));
    sandbox.hook("claude", "unknown-stop", "Stop", None);

    let after = fs::metadata(&db_path).unwrap();
    assert_eq!(after.modified().unwrap(), before_mtime);
    assert_eq!(after.len(), before_len);
}

#[test]
fn concurrent_queries_and_notify_burst_complete_cleanly() {
    let mut sandbox = Sandbox::new();
    sandbox.start();

    let mut handles = Vec::new();
    for worker in 0..6 {
        let endpoint = sandbox.endpoint.clone();
        let project = sandbox.project();
        handles.push(std::thread::spawn(move || {
            use interprocess::local_socket::Stream;
            use interprocess::local_socket::prelude::*;
            use std::io::{BufRead, BufReader, Write};

            for i in 0..10 {
                #[cfg(windows)]
                let name = endpoint
                    .clone()
                    .to_ns_name::<interprocess::local_socket::GenericNamespaced>()
                    .unwrap();
                #[cfg(unix)]
                let name = Path::new(&endpoint)
                    .to_fs_name::<interprocess::local_socket::GenericFilePath>()
                    .unwrap();
                let mut stream = Stream::connect(name).unwrap();
                let req = if worker % 2 == 0 {
                    json!({
                        "op": "notify",
                        "provider": "claude",
                        "payload": {
                            "session_id": format!("burst-{worker}-{i}"),
                            "hook_event_name": "UserPromptSubmit",
                            "pid": std::process::id(),
                            "cwd": project
                        }
                    })
                } else {
                    match i % 3 {
                        0 => json!({"op": "list_stored"}),
                        1 => json!({"op": "stats"}),
                        _ => json!({"op": "ping"}),
                    }
                };
                let mut line = serde_json::to_vec(&req).unwrap();
                line.push(b'\n');
                stream.write_all(&line).unwrap();
                stream.flush().unwrap();
                let mut reply = String::new();
                BufReader::new(stream).read_line(&mut reply).unwrap();
                let resp: Value = serde_json::from_str(&reply).unwrap();
                assert_eq!(resp["status"], "ok", "{resp}");
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(sandbox.sessions(false).len(), 30);
}

#[test]
fn oversized_hook_payload_still_updates_session_status() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let pid = std::process::id();
    sandbox.hook("claude", "big-hook", "UserPromptSubmit", Some(pid));
    sandbox.hook("claude", "big-hook", "PermissionRequest", Some(pid));
    let sessions = sandbox.sessions(false);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["status"], "waiting");

    // A PostToolUse carrying > 1 MiB of tool_response/tool_input must be
    // trimmed by `notify` and transition the session back to `running`.
    let big = "x".repeat(1500 * 1024);
    sandbox.notify(
        "claude",
        json!({
            "session_id": "big-hook",
            "hook_event_name": "PostToolUse",
            "pid": pid,
            "cwd": sandbox.project(),
            "tool_name": "Read",
            "tool_input": {"file_path": "/tmp/huge.bin", "blob": "y".repeat(256 * 1024)},
            "tool_response": {"output": big}
        }),
    );

    let sessions = sandbox.sessions(false);
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0]["status"], "running", "{sessions:?}");
}
