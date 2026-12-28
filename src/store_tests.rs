use super::*;
use crate::status::{AgentEvent, AgentEventKind, apply_event};
use serde_json::json;

#[test]
fn stats_aggregate_active_sessions_by_provider_and_status() {
    let mut store = Store::default();
    let put = |store: &mut Store, provider: &str, sid: &str, status: AgentStatus| {
        store.hooks.entry(provider.to_string()).or_default().insert(
            sid.to_string(),
            AgentSession {
                status,
                last_report_ms: now_ms(),
                ..AgentSession::default()
            },
        );
    };
    put(&mut store, "claude", "a", AgentStatus::Running);
    put(&mut store, "claude", "b", AgentStatus::Running);
    put(&mut store, "claude", "c", AgentStatus::Waiting);
    put(&mut store, "pi", "d", AgentStatus::Running);
    put(&mut store, "pi", "e", AgentStatus::Idle);
    // Inactive sessions are excluded: exited and idle hook sessions without a pid.
    put(&mut store, "pi", "f", AgentStatus::Idle);
    store.hooks.get_mut("pi").unwrap().get_mut("e").unwrap().pid = Some(std::process::id());
    store
        .hooks
        .get_mut("claude")
        .unwrap()
        .get_mut("a")
        .unwrap()
        .exited = true;

    let stats = store.stats();
    assert_eq!(stats.len(), 2);
    assert_eq!(stats[0].provider, "claude");
    assert_eq!(
        (
            stats[0].running,
            stats[0].waiting,
            stats[0].idle,
            stats[0].done,
            stats[0].total
        ),
        (1, 1, 0, 0, 2)
    );
    assert_eq!(stats[1].provider, "pi");
    assert_eq!(
        (
            stats[1].running,
            stats[1].waiting,
            stats[1].idle,
            stats[1].done,
            stats[1].total
        ),
        (1, 0, 1, 0, 2)
    );

    assert!(Store::default().stats().is_empty());
}

#[test]
fn transcript_paths_survive_persistence_and_listing_without_parent_leaks() {
    for provider in ["claude", "codex"] {
        let mut store = Store::default();
        store.update(provider, serde_json::json!({
            "session_id":"s", "hook_event_name":"UserPromptSubmit", "transcript_path":"/logs/s.jsonl"
        })).unwrap();
        store
            .update(
                provider,
                serde_json::json!({
                    "session_id":"s", "hook_event_name":"PostToolUse"
                }),
            )
            .unwrap();
        store.update(provider, serde_json::json!({
            "session_id":"s", "agent_id":"child", "hook_event_name":"UserPromptSubmit", "transcript_path":"/logs/s.jsonl"
        })).unwrap();
        let saved = serde_json::to_vec(&store).unwrap();
        let mut restored: Store = serde_json::from_slice(&saved).unwrap();
        let listed = restored.listed();
        assert_eq!(
            listed
                .iter()
                .find(|s| s.session_id == "s")
                .unwrap()
                .transcript_path
                .as_deref(),
            Some("/logs/s.jsonl")
        );
        assert!(
            listed
                .iter()
                .find(|s| s.session_id == "s:child")
                .unwrap()
                .transcript_path
                .is_none()
        );
        restored.update(provider, serde_json::json!({
            "session_id":"s", "agent_id":"child", "hook_event_name":"PostToolUse", "agent_transcript_path":"/logs/child.jsonl"
        })).unwrap();
        assert_eq!(
            restored
                .listed()
                .iter()
                .find(|s| s.session_id == "s:child")
                .unwrap()
                .transcript_path
                .as_deref(),
            Some("/logs/child.jsonl")
        );
        let mut legacy = serde_json::to_value(&listed[0]).unwrap();
        legacy.as_object_mut().unwrap().remove("transcript_path");
        assert!(
            serde_json::from_value::<ListedSession>(legacy)
                .unwrap()
                .transcript_path
                .is_none()
        );
        assert!(
            serde_json::from_value::<AgentSession>(serde_json::json!({}))
                .unwrap()
                .transcript_path
                .is_none()
        );
    }
}

#[test]
fn hook_payload_title_is_listed() {
    let mut store = Store::default();
    store
        .update(
            "claude",
            serde_json::json!({
                "session_id":"s",
                "hook_event_name":"UserPromptSubmit",
                "cwd":"/work",
                "title":"Fix the hooks"
            }),
        )
        .unwrap();
    assert_eq!(store.listed()[0].title.as_deref(), Some("Fix the hooks"));
}

#[test]
fn plugin_payload_title_is_listed() {
    let mut store = Store::default();
    store
        .update(
            "opencode",
            serde_json::json!({
                "id":"p",
                "status":{"s":"busy"},
                "titles":{"s":"Fix the plugin","other":"unused"}
            }),
        )
        .unwrap();
    assert_eq!(store.listed()[0].title.as_deref(), Some("Fix the plugin"));
}

#[test]
fn pi_skill_block_title_is_listed_as_slash_command() {
    let mut store = Store::default();
    store
        .update(
            "pi",
            serde_json::json!({
                "id":"p",
                "status":{"s":"busy"},
                "titles":{"s":"<skill name=\"review-code\" location=\"/s/SKILL.md\">body</skill>"}
            }),
        )
        .unwrap();
    assert_eq!(store.listed()[0].title.as_deref(), Some("/review-code"));
}

#[test]
fn other_providers_keep_skill_like_titles() {
    let mut store = Store::default();
    store
        .update(
            "opencode",
            serde_json::json!({
                "id":"p",
                "status":{"s":"busy"},
                "titles":{"s":"<skill name=\"review-code\" location=\"/s/SKILL.md\">body</skill>"}
            }),
        )
        .unwrap();
    assert_eq!(
        store.listed()[0].title.as_deref(),
        Some("<skill name=\"review-code\" location=\"/s/SKILL.md\">body</skill>")
    );
}

#[test]
fn plugin_and_hook_identities_do_not_collide() {
    let mut store = Store::default();
    store
        .update(
            "codex",
            serde_json::json!({"session_id":"s","hook_event_name":"PermissionRequest","cwd":"/tmp"}),
        )
        .unwrap();
    store
        .update(
            "codex",
            serde_json::json!({"id":"cli","status":{"s":"busy"}}),
        )
        .unwrap();
    let listed = store.listed();
    assert_eq!(listed.len(), 2);
    assert!(
        listed
            .iter()
            .any(|s| s.kind == SessionKind::Hook && s.status == AgentStatus::Waiting)
    );
    assert!(
        listed
            .iter()
            .any(|s| s.kind == SessionKind::Plugin && s.status == AgentStatus::Running)
    );
}

#[test]
fn busy_session_without_process_is_resumable() {
    let mut store = Store::default();
    store
        .update(
            "claude",
            serde_json::json!({
                "session_id":"abc",
                "hook_event_name":"UserPromptSubmit",
                "cwd":"/work",
                "pid": 4294967295u64
            }),
        )
        .unwrap();
    assert!(store.active().is_empty());
    let idle = Duration::from_secs(1200);
    let sessions = store.resumable(Some(idle));
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, "abc");
}

#[test]
fn dead_pid_makes_busy_cli_hook_session_inactive() {
    let mut store = Store::default();
    store
        .update(
            "agy",
            serde_json::json!({
                "conversationId": "dead-running",
                "hookEventName": "PreInvocation",
                "cwd": "/work",
                "pid": 4294967295u64
            }),
        )
        .unwrap();
    store
        .update(
            "agy",
            serde_json::json!({
                "conversationId": "live-running",
                "hookEventName": "PreInvocation",
                "cwd": "/work",
                "pid": std::process::id()
            }),
        )
        .unwrap();
    store
        .update(
            "agy",
            serde_json::json!({
                "conversationId": "no-pid-running",
                "hookEventName": "PreInvocation",
                "cwd": "/work"
            }),
        )
        .unwrap();
    store
        .update(
            "agy",
            serde_json::json!({
                "conversationId": "desktop-running",
                "hookEventName": "PreInvocation",
                "transcriptPath": "/Users/me/.gemini/antigravity/brain/desktop-running/.system_generated/logs/transcript.jsonl",
                "pid": 4294967295u64
            }),
        )
        .unwrap();

    let active: Vec<String> = store.active().into_iter().map(|s| s.session_id).collect();
    assert_eq!(
        active,
        vec!["desktop-running", "live-running", "no-pid-running"]
    );
}

#[test]
fn idle_sessions_need_an_explicit_window() {
    let mut store = Store::default();
    for event in ["UserPromptSubmit", "Stop"] {
        store
            .update(
                "claude",
                serde_json::json!({
                    "session_id":"abc",
                    "hook_event_name":event,
                    "cwd":"/work"
                }),
            )
            .unwrap();
    }
    assert!(store.resumable(None).is_empty());
    assert_eq!(store.resumable(Some(Duration::from_secs(1200))).len(), 1);
}

#[test]
fn ended_cli_session_is_resumable_within_idle_window() {
    let mut store = Store::default();
    store
        .update(
            "claude",
            serde_json::json!({
                "session_id":"abc",
                "hook_event_name":"UserPromptSubmit",
                "cwd":"/work"
            }),
        )
        .unwrap();
    store
        .update(
            "claude",
            serde_json::json!({
                "session_id":"abc",
                "hook_event_name":"SessionEnd",
                "cwd":"/work"
            }),
        )
        .unwrap();
    assert!(store.listed().is_empty());
    assert!(store.active().is_empty());
    assert!(store.resumable(None).is_empty());
    let sessions = store.resumable(Some(Duration::from_secs(1200)));
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].status, AgentStatus::Done);
    assert!(sessions[0].exited);
    store
        .hooks
        .get_mut("claude")
        .unwrap()
        .get_mut("abc")
        .unwrap()
        .last_report_ms = now_ms() - 1_300_000;
    assert!(store.resumable(Some(Duration::from_secs(1200))).is_empty());
    store
        .update(
            "claude",
            json!({
                "session_id":"abc", "hook_event_name":"UserPromptSubmit",
                "cwd":"/work", "pid":std::process::id()
            }),
        )
        .unwrap();
    assert_eq!(store.active().len(), 1);
    assert!(!store.active()[0].exited);
}

#[test]
fn closed_tabs_are_resumable_even_with_a_live_shared_server() {
    let me = std::process::id();
    let mut store = Store::default();
    store
        .update(
            "opencode",
            json!({
                "id":"server", "pid":me, "cwd":"/work",
                "status":{"closed":"idle", "open":"idle", "old":"idle"}
            }),
        )
        .unwrap();
    store
        .update(
            "opencode",
            json!({
                "id":"host", "pid":me, "cwd":"/work", "status":{},
                "tabs":["closed", "open", "old"]
            }),
        )
        .unwrap();
    store
        .update(
            "opencode",
            json!({
                "id":"host", "pid":me, "cwd":"/work", "status":{},
                "tabs":["open"]
            }),
        )
        .unwrap();
    assert_eq!(store.listed().len(), 1);
    assert!(store.resumable(None).is_empty());
    let sessions = store.resumable(Some(Duration::from_secs(1200)));
    assert_eq!(
        sessions
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        ["closed", "old"]
    );
    store
        .snapshots
        .get_mut("opencode")
        .unwrap()
        .get_mut("server")
        .unwrap()
        .last_report_ms = now_ms() - 1_300_000;
    assert!(store.resumable(Some(Duration::from_secs(1200))).is_empty());
}

#[test]
fn closed_tabs_remain_resumable_after_the_host_exits() {
    let mut store = Store::default();
    store
        .update(
            "opencode",
            json!({
                "id":"server", "pid":u32::MAX, "cwd":"/work", "status":{"closed":"idle"}
            }),
        )
        .unwrap();
    store
        .update(
            "opencode",
            json!({
                "id":"host", "pid":u32::MAX, "cwd":"/work", "status":{}, "tabs":["closed"]
            }),
        )
        .unwrap();
    assert!(store.listed().is_empty());
    assert_eq!(store.resumable(Some(Duration::from_secs(1200))).len(), 1);
    store.mark_removed("opencode", "closed");
    assert!(store.resumable(Some(Duration::from_secs(1200))).is_empty());
}

#[test]
fn idle_desktop_sessions_are_not_cli_resumable() {
    let mut store = Store::default();
    for event in ["UserPromptSubmit", "Stop", "SessionEnd"] {
        store
            .update(
                "claude",
                json!({
                    "session_id":"desktop", "hook_event_name":event,
                    "cwd":"/work", "entrypoint":"claude-desktop"
                }),
            )
            .unwrap();
        if event != "UserPromptSubmit" {
            assert!(store.resumable(Some(Duration::from_secs(1200))).is_empty());
        }
    }
}

#[test]
fn apply_event_roundtrip_through_store() {
    let mut sessions = BTreeMap::new();
    apply_event(
        &mut sessions,
        AgentEvent::new("s", AgentEventKind::PromptSubmit),
    );
    assert_eq!(sessions["s"].status, AgentStatus::Running);
}

#[test]
fn idle_session_uses_previous_heartbeat_window() {
    let mut store = Store::default();
    store
        .update(
            "claude",
            serde_json::json!({
                "session_id":"abc",
                "hook_event_name":"UserPromptSubmit",
                "cwd":"/work"
            }),
        )
        .unwrap();
    store
        .update(
            "claude",
            serde_json::json!({
                "session_id":"abc",
                "hook_event_name":"Stop",
                "cwd":"/work"
            }),
        )
        .unwrap();
    {
        let session = store
            .hooks
            .get_mut("claude")
            .unwrap()
            .get_mut("abc")
            .unwrap();
        session.last_report_ms = 1_000;
    }
    store.previous_heartbeat_ms = Some(1_000 + 10 * 60 * 1000);
    assert_eq!(store.resumable(Some(Duration::from_secs(20 * 60))).len(), 1);
    store.previous_heartbeat_ms = Some(1_000 + 30 * 60 * 1000);
    assert!(
        store
            .resumable(Some(Duration::from_secs(20 * 60)))
            .is_empty()
    );
}

#[test]
fn desktop_busy_sessions_are_resumable_for_list() {
    let mut store = Store::default();
    store
        .update(
            "claude",
            serde_json::json!({
                "session_id":"desk",
                "hook_event_name":"UserPromptSubmit",
                "cwd":"/work",
                "entrypoint":"claude-desktop"
            }),
        )
        .unwrap();
    let sessions = store.resumable(Some(Duration::from_secs(1200)));
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].source, Source::Desktop);
}

#[test]
fn missing_cwd_and_live_pid_are_not_resumable() {
    let mut store = Store::default();
    store
        .update(
            "claude",
            serde_json::json!({
                "session_id":"nocwd",
                "hook_event_name":"UserPromptSubmit"
            }),
        )
        .unwrap();
    store
        .update(
            "claude",
            serde_json::json!({
                "session_id":"live",
                "hook_event_name":"UserPromptSubmit",
                "cwd":"/work",
                "pid": std::process::id()
            }),
        )
        .unwrap();
    assert!(store.resumable(Some(Duration::from_secs(1200))).is_empty());
}

#[test]
fn removed_sessions_stay_hidden_unless_running_or_waiting() {
    let mut store = Store::default();
    store
        .update(
            "claude",
            serde_json::json!({
                "session_id":"abc",
                "hook_event_name":"UserPromptSubmit",
                "cwd":"/work"
            }),
        )
        .unwrap();
    store.mark_removed("claude", "abc");
    assert!(store.listed().is_empty());
    assert!(store.is_manual_removal("claude", "abc"));

    store
        .update(
            "claude",
            serde_json::json!({
                "session_id":"abc",
                "hook_event_name":"Stop",
                "cwd":"/work"
            }),
        )
        .unwrap();
    assert!(store.listed().is_empty());
    assert!(store.is_manual_removal("claude", "abc"));

    store
        .update(
            "claude",
            serde_json::json!({
                "session_id":"abc",
                "hook_event_name":"PermissionRequest",
                "cwd":"/work"
            }),
        )
        .unwrap();
    assert_eq!(store.listed().len(), 1);
    assert_eq!(store.listed()[0].status, AgentStatus::Waiting);
    assert!(store.is_manual_removal("claude", "abc"));
    assert!(store.resumable(Some(Duration::from_secs(1200))).is_empty());

    store
        .update(
            "claude",
            serde_json::json!({
                "session_id":"abc",
                "hook_event_name":"Stop",
                "cwd":"/work"
            }),
        )
        .unwrap();
    assert!(store.listed().is_empty());
    assert!(store.is_manual_removal("claude", "abc"));
}

#[test]
fn plugin_heartbeat_does_not_restore_a_removed_session() {
    let mut store = Store::default();
    let me = std::process::id();
    let idle = serde_json::json!({"id":"s", "pid": me, "cwd":"/work", "status":{"s":"idle"}});
    store.update("dsh", idle.clone()).unwrap();
    store.mark_removed("dsh", "s");
    assert!(store.listed().is_empty());

    store.update("dsh", idle).unwrap();
    assert!(store.listed().is_empty());
    assert!(store.is_manual_removal("dsh", "s"));

    store
        .update(
            "dsh",
            serde_json::json!({"id":"s", "pid": me, "cwd":"/work", "status":{"s":"busy"}}),
        )
        .unwrap();
    assert_eq!(store.listed().len(), 1);
    assert_eq!(store.listed()[0].status, AgentStatus::Running);
    assert!(store.is_manual_removal("dsh", "s"));

    store
        .update(
            "dsh",
            serde_json::json!({"id":"s", "pid": me, "cwd":"/work", "status":{"s":"idle"}, "blocking":["s"]}),
        )
        .unwrap();
    assert_eq!(store.listed()[0].status, AgentStatus::Waiting);

    store
        .update(
            "dsh",
            serde_json::json!({"id":"s", "pid": me, "cwd":"/work", "status":{"s":"idle"}}),
        )
        .unwrap();
    assert!(store.listed().is_empty());
    assert!(store.is_manual_removal("dsh", "s"));
}

fn hook(store: &mut Store, event: &str) {
    store
        .update(
            "claude",
            serde_json::json!({"session_id":"abc", "hook_event_name":event, "cwd":"/work"}),
        )
        .unwrap();
}

#[test]
fn tool_hooks_mid_turn_do_not_restore_a_removed_session() {
    let mut store = Store::default();
    hook(&mut store, "UserPromptSubmit");
    store.mark_removed("claude", "abc");
    hook(&mut store, "PreToolUse");
    hook(&mut store, "PostToolUse");
    assert!(store.listed().is_empty());

    hook(&mut store, "Stop");
    hook(&mut store, "UserPromptSubmit");
    assert_eq!(store.listed().len(), 1);
}

#[test]
fn stored_keeps_removed_sessions_for_id_lookups() {
    let mut store = Store::default();
    hook(&mut store, "UserPromptSubmit");
    hook(&mut store, "Stop");
    store.mark_removed("claude", "abc");
    assert!(store.listed().is_empty());
    let stored = store.stored();
    assert_eq!(stored.len(), 1);
    assert!(stored[0].hidden);
    assert!(store.resumable(None).is_empty());
}

#[test]
fn a_dead_instance_busy_snapshot_does_not_block_revival() {
    let mut store = Store::default();
    let me = std::process::id();
    store
        .update(
            "opencode",
            serde_json::json!({"id":"dead", "pid": u32::MAX, "cwd":"/work", "status":{"s":"busy"}}),
        )
        .unwrap();
    store.mark_removed("opencode", "s");
    store
        .update(
            "opencode",
            serde_json::json!({"id":"live", "pid": me, "cwd":"/work", "status":{"s":"idle"}}),
        )
        .unwrap();
    assert!(store.listed().is_empty());
    store
        .update(
            "opencode",
            serde_json::json!({"id":"live", "pid": me, "cwd":"/work", "status":{"s":"busy"}}),
        )
        .unwrap();
    assert_eq!(store.listed().len(), 1);
}

#[test]
fn a_removed_session_busy_at_server_start_is_listed() {
    let mut store = Store::default();
    let me = std::process::id();
    let busy = serde_json::json!({"id":"s", "pid": me, "cwd":"/work", "status":{"s":"busy"}});
    store.update("dsh", busy.clone()).unwrap();
    store.mark_removed("dsh", "s");
    store.revived.clear();
    store.on_server_start();
    store.update("dsh", busy).unwrap();
    assert_eq!(store.listed().len(), 1);
}

#[test]
fn resume_hide_clears_when_the_session_reports_idle() {
    let mut store = Store::default();
    let me = std::process::id();
    let idle = serde_json::json!({"id":"s", "pid": me, "cwd":"/work", "status":{"s":"idle"}});
    store.update("opencode", idle.clone()).unwrap();
    store.mark_resumed("opencode", "s");
    assert!(store.listed().is_empty());
    assert!(!store.is_manual_removal("opencode", "s"));

    store.update("opencode", idle).unwrap();
    assert_eq!(store.listed().len(), 1);
    assert!(!store.is_removed("opencode", "s"));
}

#[test]
fn quiet_sessions_stay_hidden_unless_running_or_waiting() {
    let mut store = Store::default();
    let me = std::process::id();
    store
        .update(
            "dsh",
            serde_json::json!({"id":"s", "pid": me, "cwd":"/work", "status":{"s":"idle"}}),
        )
        .unwrap();
    store
        .quiet
        .entry("dsh".into())
        .or_default()
        .insert("s".into());
    assert!(store.listed().is_empty());

    store
        .update(
            "dsh",
            serde_json::json!({"id":"s", "pid": me, "cwd":"/work", "status":{"s":"busy"}}),
        )
        .unwrap();
    assert_eq!(store.listed().len(), 1);

    store
        .update(
            "dsh",
            serde_json::json!({"id":"s", "pid": me, "cwd":"/work", "status":{"s":"idle"}}),
        )
        .unwrap();
    assert!(store.listed().is_empty());
}

#[test]
fn prune_drops_stale_sessions_and_their_tombstones() {
    let mut store = Store::default();
    for sid in ["old", "fresh", "live"] {
        store
            .update(
                "claude",
                serde_json::json!({
                    "session_id": sid,
                    "hook_event_name": "UserPromptSubmit",
                    "cwd": "/work"
                }),
            )
            .unwrap();
    }
    {
        let bucket = store.hooks.get_mut("claude").unwrap();
        bucket.get_mut("old").unwrap().last_report_ms = 1_000;
        bucket.get_mut("fresh").unwrap().last_report_ms = 999_999;
        let live = bucket.get_mut("live").unwrap();
        live.last_report_ms = 1_000;
        live.pid = Some(std::process::id());
    }
    store.mark_removed("claude", "old");
    // Older than the retention window, so pruning the stale session drops the
    // removal with it. A recent removal is kept even after its row is gone.
    store
        .removed
        .get_mut("claude")
        .unwrap()
        .insert("old".into(), 1_000 | super::MANUAL_REMOVAL);
    assert!(store.prune(1_000_000, Duration::from_secs(60)));
    let bucket = &store.hooks["claude"];
    assert!(!bucket.contains_key("old"));
    assert!(bucket.contains_key("fresh"));
    assert!(bucket.contains_key("live"));
    assert!(!store.is_removed("claude", "old"));
}

#[test]
fn prune_is_noop_when_sessions_are_recent() {
    let mut store = Store::default();
    store
        .update(
            "claude",
            serde_json::json!({
                "session_id": "abc",
                "hook_event_name": "UserPromptSubmit",
                "cwd": "/work"
            }),
        )
        .unwrap();
    let now = store.hooks["claude"]["abc"].last_report_ms;
    assert!(!store.prune(now, Duration::from_secs(60)));
}

#[test]
fn duplicate_snapshots_deduplicate_by_session() {
    let mut store = Store::default();
    for instance in ["1", "2"] {
        store
            .update(
                "opencode",
                serde_json::json!({
                    "id": instance,
                    "cwd":"/work",
                    "status":{"same":"idle"}
                }),
            )
            .unwrap();
    }
    let listed = store.listed();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].session_id, "same");
}

#[test]
fn tui_tab_heartbeat_attributes_pane_pid_and_front_session() {
    let me = std::process::id();
    let mut store = Store::default();
    store
        .update(
            "opencode",
            serde_json::json!({
                "id":"100:server",
                "pid":100,
                "cwd":"/work",
                "status":{"a":"busy","b":"idle"}
            }),
        )
        .unwrap();
    store
        .update(
            "opencode",
            serde_json::json!({
                "id": me.to_string(),
                "pid": me,
                "cwd":"/work",
                "status":{},
                "front":"a",
                "tabs":["a","b"]
            }),
        )
        .unwrap();
    let listed = store.listed();
    assert_eq!(listed.len(), 2);
    let a = listed.iter().find(|s| s.session_id == "a").unwrap();
    assert_eq!(a.pane_pid, Some(me));
    assert!(a.front);
    assert_eq!(a.pid, Some(100));
    let b = listed.iter().find(|s| s.session_id == "b").unwrap();
    assert_eq!(b.pane_pid, Some(me));
    assert!(!b.front);
}

#[test]
fn closed_tabs_leave_the_list_once_hosts_report() {
    let me = std::process::id();
    let mut store = Store::default();
    store
        .update(
            "opencode",
            serde_json::json!({
                "id":"100:server",
                "pid":100,
                "cwd":"/work",
                "status":{"a":"busy","b":"idle","c":"idle"}
            }),
        )
        .unwrap();
    // Without a host reporting tabs (a headless run), every session stays.
    assert_eq!(store.listed().len(), 3);
    assert!(store.listed().iter().all(|session| !session.tabbed));

    store
        .update(
            "opencode",
            serde_json::json!({
                "id": me.to_string(),
                "pid": me,
                "cwd":"/work",
                "status":{},
                "front":"a",
                "tabs":["a","b"]
            }),
        )
        .unwrap();
    let listed = store.listed();
    let ids: Vec<&str> = listed.iter().map(|s| s.session_id.as_str()).collect();
    assert_eq!(ids, ["a", "b"]);
    // Busy sessions stay visible even outside every tab.
    store
        .update(
            "opencode",
            serde_json::json!({
                "id":"100:server",
                "pid":100,
                "cwd":"/work",
                "status":{"a":"busy","b":"idle","c":"busy"}
            }),
        )
        .unwrap();
    let listed = store.listed();
    let ids: Vec<&str> = listed.iter().map(|s| s.session_id.as_str()).collect();
    assert_eq!(ids, ["a", "b", "c"]);
    // The busy session outside every tab still belongs to a tabbing TUI, so
    // the shared server's pid must not locate a pane for it.
    let closed = &listed[2];
    assert!(closed.tabbed && closed.pane_pid.is_none());
}

#[test]
fn closing_the_last_host_hides_its_sessions_for_good() {
    let mut store = Store::default();
    store
        .update(
            "opencode",
            serde_json::json!({
                "id":"100:server",
                "pid":100,
                "cwd":"/work",
                "status":{"a":"idle","b":"idle"}
            }),
        )
        .unwrap();
    // The TUI reported its tabs once, then closed; its pid is gone.
    store
        .update(
            "opencode",
            serde_json::json!({
                "id":"999999",
                "pid":999999,
                "cwd":"/work",
                "status":{},
                "front":"a",
                "tabs":["a","b"]
            }),
        )
        .unwrap();
    assert!(store.listed().is_empty());
    // A headless run never hosted as a tab still shows until it goes stale.
    store
        .update(
            "opencode",
            serde_json::json!({
                "id":"200:server",
                "pid":200,
                "cwd":"/other",
                "status":{"h":"idle"}
            }),
        )
        .unwrap();
    let listed = store.listed();
    let ids: Vec<&str> = listed.iter().map(|s| s.session_id.as_str()).collect();
    assert_eq!(ids, ["h"]);
}

#[test]
fn host_attribution_prefers_the_pane_showing_the_session_in_front() {
    let session = |sid: &str| {
        let mut session = plugin_session(sid);
        attribute_host(
            &mut session,
            &[
                SessionHost {
                    provider: "opencode".into(),
                    pid: 10,
                    front: Some("a".into()),
                    tabs: ["a".into(), "b".into()].into_iter().collect(),
                    last_report_ms: 5,
                },
                SessionHost {
                    provider: "opencode".into(),
                    pid: 20,
                    front: Some("b".into()),
                    tabs: ["a".into(), "b".into()].into_iter().collect(),
                    last_report_ms: 6,
                },
            ],
        );
        session
    };
    let a = session("a");
    assert_eq!(a.pane_pid, Some(10));
    assert!(a.front);
    let b = session("b");
    assert_eq!(b.pane_pid, Some(20));
    assert!(b.front);

    // A session background in every host attaches to the most recent one
    // without claiming its content.
    let mut c = plugin_session("c");
    attribute_host(
        &mut c,
        &[
            SessionHost {
                provider: "opencode".into(),
                pid: 10,
                front: Some("a".into()),
                tabs: ["a".into(), "c".into()].into_iter().collect(),
                last_report_ms: 5,
            },
            SessionHost {
                provider: "opencode".into(),
                pid: 20,
                front: Some("a".into()),
                tabs: ["a".into(), "c".into()].into_iter().collect(),
                last_report_ms: 6,
            },
        ],
    );
    assert_eq!(c.pane_pid, Some(20));
    assert!(!c.front);

    // Hosts for other providers or unknown sessions do not attribute.
    let mut d = plugin_session("d");
    attribute_host(
        &mut d,
        &[SessionHost {
            provider: "pi".into(),
            pid: 30,
            front: Some("d".into()),
            tabs: ["d".into()].into_iter().collect(),
            last_report_ms: 5,
        }],
    );
    assert_eq!(d.pane_pid, None);
    assert!(!d.front);
}

fn plugin_session(sid: &str) -> ListedSession {
    ListedSession {
        provider: "opencode".into(),
        session_id: sid.into(),
        status: AgentStatus::Idle,
        source: crate::status::Source::Cli,
        cwd: Some("/work".into()),
        cmdline: Vec::new(),
        pid: Some(100),
        created_ms: 0,
        last_report_ms: 0,
        kind: SessionKind::Plugin,
        parent_id: None,
        transcript_path: None,
        exited: false,
        title: None,
        pane_pid: None,
        front: false,
        tabbed: false,
        memo: None,
        turns_started: 0,
        turns_ended: 0,
        delegator: None,
        hidden: false,
        connected: false,
    }
}

#[test]
fn persistent_plugin_stays_active_without_heartbeats_and_exits_on_eof() {
    let mut store = Store::default();
    store
        .update(
            "omp",
            json!({
                "id": "inst",
                "pid": std::process::id(),
                "cwd": "/work",
                "status": {"s1": "busy"}
            }),
        )
        .unwrap();
    store.mark_connected("omp", "inst", 1);

    // Simulate an hour of idle silence with zero heartbeats.
    let future = now_ms() + 3_600_000;
    let listed = store.listed();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].connected);
    assert!(listed[0].is_active(future));

    // A newer connection taking over before the old one closes is not clobbered.
    store.mark_connected("omp", "inst", 2);
    assert!(store.disconnect(1).is_empty());
    assert!(store.is_connected("omp", "inst"));
    assert_eq!(store.active().len(), 1);

    // Disconnecting the owning connection immediately marks the snapshot exited.
    let exited = store.disconnect(2);
    assert_eq!(exited, vec![("omp".to_string(), "inst".to_string())]);
    assert!(store.active().is_empty());
    assert!(store.listed().is_empty());
    // Kept in stored() and immediately resumable because it exited while busy.
    assert_eq!(store.stored().len(), 1);
    assert!(store.stored()[0].exited);
    assert_eq!(store.resumable(None).len(), 1);
}

#[test]
fn disconnect_refreshes_last_report_ms_so_long_idle_session_and_memo_survive_prune() {
    let mut store = Store::default();
    let now = now_ms();
    store
        .update(
            "omp",
            json!({
                "id": "inst",
                "pid": std::process::id(),
                "cwd": "/work",
                "status": {"s1": "idle"}
            }),
        )
        .unwrap();
    store.mark_connected("omp", "inst", 7);
    store.set_memo("omp", "s1", "important note");
    // Simulate a persistent session that sat idle for 8 days (> 7d retention).
    let eight_days_ms = 8 * 24 * 60 * 60 * 1000;
    store
        .snapshots
        .get_mut("omp")
        .unwrap()
        .get_mut("inst")
        .unwrap()
        .last_report_ms = now.saturating_sub(eight_days_ms);

    // Connected snapshot is protected from pruning.
    assert!(!store.prune(now, SESSION_RETENTION));
    assert_eq!(store.memo("omp", "s1"), Some("important note"));

    // Closing the socket refreshes last_report_ms so retention and --idle run from close time.
    let exited = store.disconnect(7);
    assert_eq!(exited, vec![("omp".to_string(), "inst".to_string())]);
    assert!(store.snapshots["omp"]["inst"].last_report_ms >= now);
    assert!(!store.prune(now_ms(), SESSION_RETENTION));
    assert_eq!(store.memo("omp", "s1"), Some("important note"));
    assert_eq!(store.resumable(Some(Duration::from_secs(20 * 60))).len(), 1);
}

#[test]
fn non_persistent_plugin_liveness_follows_pid_alive() {
    let mut store = Store::default();
    store
        .update(
            "pi",
            json!({
                "id": "live",
                "pid": std::process::id(),
                "cwd": "/work",
                "status": {"s-live": "idle"}
            }),
        )
        .unwrap();
    store
        .update(
            "pi",
            json!({
                "id": "dead",
                "pid": u32::MAX,
                "cwd": "/work",
                "status": {"s-dead": "busy"}
            }),
        )
        .unwrap();
    let future = now_ms() + 3_600_000;
    let listed = store.listed();
    let live = listed.iter().find(|s| s.session_id == "s-live").unwrap();
    let dead = listed.iter().find(|s| s.session_id == "s-dead").unwrap();
    assert!(live.is_active(future));
    assert!(!dead.is_active(now_ms()));
}

#[test]
fn plugin_blocking_is_waiting_and_stale_is_inactive() {
    let mut store = Store::default();
    store
        .update(
            "opencode",
            serde_json::json!({
                "id":"a:b",
                "status":{"c":"busy"}
            }),
        )
        .unwrap();
    store
        .update(
            "opencode",
            serde_json::json!({
                "id":"a",
                "status":{"b:c":"idle"},
                "blocking":["b:c"]
            }),
        )
        .unwrap();
    let listed = store.listed();
    assert!(
        listed
            .iter()
            .any(|s| s.session_id == "c" && s.status == AgentStatus::Running)
    );
    assert!(
        listed
            .iter()
            .any(|s| s.session_id == "b:c" && s.status == AgentStatus::Waiting)
    );
    let now = now_ms();
    assert!(listed.iter().all(|s| s.is_active(now)));
    assert!(
        listed
            .iter()
            .all(|s| !s.is_active(now + PLUGIN_STALE.as_millis() as u64 + 1))
    );
}

#[test]
fn rejects_invalid_notify_payloads() {
    let mut store = Store::default();
    assert!(store.update("claude", serde_json::json!([])).is_err());
    assert!(
        store
            .update("opencode", serde_json::json!({"status":{}}))
            .is_err()
    );
    assert!(
        store
            .update(
                "opencode",
                serde_json::json!({"id":"p","status":{"s":"nope"}})
            )
            .is_err()
    );
    assert!(
        store
            .update(
                "opencode",
                serde_json::json!({"id":"p","status":{},"blocking":[1]})
            )
            .is_err()
    );
    assert!(
        store
            .update(
                "opencode",
                serde_json::json!({"id":"p","status":{},"titles":{"s":1}})
            )
            .is_err()
    );
}

#[test]
fn hook_reports_mark_the_session_as_hook_tracked() {
    let mut store = Store::default();
    store
        .update(
            "claude",
            serde_json::json!({"session_id":"abc","hook_event_name":"UserPromptSubmit"}),
        )
        .unwrap();
    assert!(store.hooks["claude"]["abc"].hooked);
}

fn listed_turns(store: &Store, sid: &str) -> (u64, u64) {
    let session = store
        .stored()
        .into_iter()
        .find(|session| session.session_id == sid)
        .unwrap();
    (session.turns_started, session.turns_ended)
}

#[test]
fn plugin_reports_count_turn_edges_per_session() {
    let mut store = Store::default();
    let report = |store: &mut Store, status: Value, blocking: Vec<&str>| {
        store
            .update(
                "pi",
                json!({"id":"p", "status":status, "blocking":blocking}),
            )
            .unwrap();
    };
    report(&mut store, json!({"a":"idle"}), vec![]);
    assert_eq!(listed_turns(&store, "a"), (0, 0));
    // A session first seen busy starts a turn like one seen going busy.
    report(&mut store, json!({"a":"busy", "b":"busy"}), vec![]);
    assert_eq!(listed_turns(&store, "a"), (1, 0));
    assert_eq!(listed_turns(&store, "b"), (1, 0));
    // Retrying and blocking are still busy; only idle ends the turn.
    report(&mut store, json!({"a":"retry", "b":"idle"}), vec!["a"]);
    assert_eq!(listed_turns(&store, "a"), (1, 0));
    assert_eq!(listed_turns(&store, "b"), (1, 1));
    report(&mut store, json!({"a":"idle", "b":"idle"}), vec![]);
    assert_eq!(listed_turns(&store, "a"), (1, 1));
    // Heartbeats repeating a level change nothing.
    report(&mut store, json!({"a":"idle", "b":"idle"}), vec![]);
    assert_eq!(listed_turns(&store, "a"), (1, 1));
    assert_eq!(listed_turns(&store, "b"), (1, 1));
    // An idle session blocked on a question is waiting, which is busy.
    report(&mut store, json!({"a":"idle"}), vec!["a"]);
    assert_eq!(listed_turns(&store, "a"), (2, 1));
    // Another reporting instance continues the session's count.
    store
        .update("pi", json!({"id":"q", "status":{"a":"idle"}}))
        .unwrap();
    assert_eq!(listed_turns(&store, "a"), (2, 2));
}

#[test]
fn hook_turn_counters_are_listed_and_session_end_is_not_a_turn_end() {
    let mut store = Store::default();
    let hook = |store: &mut Store, event: &str| {
        store
            .update(
                "claude",
                json!({"session_id":"s", "hook_event_name":event, "cwd":"/work"}),
            )
            .unwrap();
    };
    hook(&mut store, "UserPromptSubmit");
    hook(&mut store, "Stop");
    assert_eq!(listed_turns(&store, "s"), (1, 1));
    hook(&mut store, "UserPromptSubmit");
    hook(&mut store, "SessionEnd");
    assert!(store.stored()[0].exited);
    assert_eq!(listed_turns(&store, "s"), (2, 1));
}

#[test]
fn delegators_are_kept_once_reported_and_listed_for_both_kinds() {
    let mut store = Store::default();
    store
        .update(
            "claude",
            json!({"session_id":"h", "hook_event_name":"UserPromptSubmit", "delegator":"boss12"}),
        )
        .unwrap();
    // A later report without the field, such as from a hook whose process
    // lost the variable, keeps the stored value.
    store
        .update(
            "claude",
            json!({"session_id":"h", "hook_event_name":"Stop"}),
        )
        .unwrap();
    store
        .update(
            "opencode",
            json!({"id":"server", "status":{"a":"busy"}, "delegator":"boss12"}),
        )
        .unwrap();
    store
        .update(
            "opencode",
            json!({"id":"tui", "pid":u32::MAX, "status":{}, "tabs":["b"], "delegator":"other1"}),
        )
        .unwrap();
    store
        .update(
            "opencode",
            json!({"id":"server", "status":{"a":"busy", "b":"idle"}}),
        )
        .unwrap();
    let delegator = |sid: &str| {
        store
            .stored()
            .into_iter()
            .find(|session| session.session_id == sid)
            .unwrap()
            .delegator
    };
    assert_eq!(delegator("h").as_deref(), Some("boss12"));
    assert_eq!(delegator("a").as_deref(), Some("boss12"));
    assert_eq!(delegator("b").as_deref(), Some("other1"));
    store.snapshots.clear();
    assert!(store.prune(now_ms(), Duration::from_secs(60)));
    assert!(store.delegators.is_empty());
}

#[test]
fn prune_drops_turn_counters_of_forgotten_sessions() {
    let mut store = Store::default();
    store
        .update(
            "pi",
            json!({"id":"p", "status":{"gone":"busy", "kept":"busy"}}),
        )
        .unwrap();
    store
        .update("pi", json!({"id":"p", "status":{"kept":"busy"}}))
        .unwrap();
    assert!(store.turns["pi"].contains_key("gone"));
    let now = store.snapshots["pi"]["p"].last_report_ms;
    assert!(store.prune(now, Duration::from_secs(60)));
    assert!(!store.turns["pi"].contains_key("gone"));
    assert_eq!(store.turns["pi"]["kept"].started, 1);
}

#[test]
fn display_id_is_stable_short_and_provider_scoped() {
    let first = display_id("claude", "abc");
    assert_eq!(first.len(), 6);
    assert_eq!(first, display_id("claude", "abc"));
    assert_ne!(first, display_id("claude", "xyz"));
    assert_ne!(first, display_id("codex", "abc"));
    assert!(first.chars().all(|c| c.is_ascii_alphanumeric()));
}

#[test]
fn memo_overrides_title_and_clears_on_empty() {
    let mut store = Store::default();
    store
        .update(
            "claude",
            serde_json::json!({"session_id":"abc","hook_event_name":"UserPromptSubmit","title":"Detected title"}),
        )
        .unwrap();
    store.set_memo("claude", "abc", " My note ");
    let listed = store.listed();
    assert_eq!(listed[0].memo.as_deref(), Some("My note"));
    assert_eq!(listed[0].display_title(), Some("My note"));
    assert_eq!(store.stored()[0].memo.as_deref(), Some("My note"));
    store.set_memo("claude", "abc", "   ");
    let listed = store.listed();
    assert_eq!(listed[0].memo, None);
    assert_eq!(listed[0].display_title(), Some("Detected title"));
    assert!(store.memos.is_empty());
}

#[test]
fn memo_collapses_whitespace_to_single_line() {
    let mut store = Store::default();
    store.set_memo("claude", "abc", "  a note\nwith\ttabs  ");
    assert_eq!(store.memo("claude", "abc"), Some("a note with tabs"));
}

#[test]
fn memo_applies_to_hook_and_plugin_entries_with_the_same_session_id() {
    let mut store = Store::default();
    store
        .update(
            "claude",
            serde_json::json!({"session_id":"s","hook_event_name":"UserPromptSubmit"}),
        )
        .unwrap();
    store
        .update(
            "claude",
            serde_json::json!({"id":"instance","status":{"s":"busy"}}),
        )
        .unwrap();
    store.set_memo("claude", "s", "shared note");
    let listed = store.listed();
    assert_eq!(listed.len(), 2);
    assert!(
        listed
            .iter()
            .all(|session| session.memo.as_deref() == Some("shared note"))
    );
}

#[test]
fn prune_drops_memos_of_dead_sessions() {
    let mut store = Store::default();
    store
        .update(
            "claude",
            serde_json::json!({"session_id":"abc","hook_event_name":"UserPromptSubmit"}),
        )
        .unwrap();
    store.set_memo("claude", "abc", "note");
    store.set_memo("claude", "ghost", "stale");
    assert!(store.prune(now_ms(), SESSION_RETENTION));
    assert_eq!(store.memo("claude", "abc"), Some("note"));
    assert_eq!(store.memo("claude", "ghost"), None);
}

#[test]
fn seq_increments_on_state_changes_and_stays_flat_on_noops() {
    let mut store = Store::default();
    assert_eq!(store.seq(), 0);

    // Ignored hook does not bump seq.
    store
        .update(
            "claude",
            serde_json::json!({"session_id":"ghost","hook_event_name":"Stop"}),
        )
        .unwrap();
    assert_eq!(store.seq(), 0);

    // Real hook bumps seq; repeated identical hook does not.
    store
        .update(
            "claude",
            serde_json::json!({"session_id":"s1","hook_event_name":"UserPromptSubmit","cwd":"/work"}),
        )
        .unwrap();
    let s1 = store.seq();
    assert!(s1 > 0);
    store
        .update(
            "claude",
            serde_json::json!({"session_id":"s1","hook_event_name":"PreToolUse","cwd":"/work"}),
        )
        .unwrap();
    assert_eq!(store.seq(), s1);

    // Memo bumps only when changed.
    assert!(store.set_memo("claude", "s1", "hello"));
    let s2 = store.seq();
    assert!(s2 > s1);
    assert!(!store.set_memo("claude", "s1", "  hello  "));
    assert_eq!(store.seq(), s2);

    // Snapshot, mark_connected, and disconnect bump seq; duplicate snapshot does not.
    let snap = serde_json::json!({"id":"inst","cwd":"/work","status":{"p1":"busy"}});
    store.update("omp", snap.clone()).unwrap();
    let s3 = store.seq();
    assert!(s3 > s2);
    store.update("omp", snap).unwrap();
    assert_eq!(store.seq(), s3);

    assert!(store.mark_connected("omp", "inst", 7));
    let s4 = store.seq();
    assert!(s4 > s3);
    assert!(!store.mark_connected("omp", "inst", 7));
    assert_eq!(store.seq(), s4);

    assert!(!store.disconnect(7).is_empty());
    let s5 = store.seq();
    assert!(s5 > s4);

    // Quiet set bumps only on actual change.
    let mut quiet = BTreeMap::new();
    quiet.insert("dsh".into(), BTreeSet::from(["q1".into()]));
    assert!(store.set_quiet(quiet.clone()));
    let s6 = store.seq();
    assert!(s6 > s5);
    assert!(!store.set_quiet(quiet));
    assert_eq!(store.seq(), s6);
}
