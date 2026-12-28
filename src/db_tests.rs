use super::*;
use crate::paths::Context;
use tempfile::tempdir;

#[test]
fn heartbeat_does_not_rewrite_sessions() {
    let root = tempdir().unwrap();
    let ctx = Context::for_test(root.path(), &root.path().join("agent-berth"));
    std::fs::create_dir_all(&ctx.state_dir).unwrap();
    let db = open(&ctx).unwrap();
    let mut store = Store::default();
    let change = store
        .update(
            "claude",
            serde_json::json!({
                "session_id": "abc",
                "hook_event_name": "UserPromptSubmit",
                "cwd": "/work"
            }),
        )
        .unwrap();
    persist_change(&db, &store, &change).unwrap();
    store.heartbeat();
    persist_heartbeats(&db, &store).unwrap();
    drop(db);

    let loaded = load_from_path(&ctx).unwrap();
    assert_eq!(loaded.hooks["claude"]["abc"].cwd.as_deref(), Some("/work"));
    assert_eq!(loaded.last_heartbeat_ms, store.last_heartbeat_ms);
}

#[test]
fn session_end_persists_done_session_for_resume() {
    let root = tempdir().unwrap();
    let ctx = Context::for_test(root.path(), &root.path().join("agent-berth"));
    std::fs::create_dir_all(&ctx.state_dir).unwrap();
    let db = open(&ctx).unwrap();
    let mut store = Store::default();
    for sid in ["keep", "drop"] {
        let change = store
            .update(
                "claude",
                serde_json::json!({
                    "session_id": sid,
                    "hook_event_name": "UserPromptSubmit",
                    "cwd": "/work"
                }),
            )
            .unwrap();
        persist_change(&db, &store, &change).unwrap();
    }
    let change = store
        .update(
            "claude",
            serde_json::json!({"session_id":"drop","hook_event_name":"SessionEnd"}),
        )
        .unwrap();
    persist_change(&db, &store, &change).unwrap();
    drop(db);

    let loaded = load_from_path(&ctx).unwrap();
    assert!(loaded.hooks["claude"].contains_key("keep"));
    assert!(loaded.hooks["claude"]["drop"].exited);
    assert_eq!(
        loaded.hooks["claude"]["drop"].status,
        crate::status::AgentStatus::Done
    );
    assert_eq!(loaded.listed().len(), 1);
    assert!(
        loaded
            .resumable(None)
            .iter()
            .all(|session| session.session_id != "drop")
    );
    assert!(
        loaded
            .resumable(Some(Duration::from_secs(1200)))
            .iter()
            .any(|session| session.session_id == "drop")
    );
}

#[test]
fn persists_plugin_snapshot_and_heartbeats() {
    let root = tempdir().unwrap();
    let ctx = Context::for_test(root.path(), &root.path().join("agent-berth"));
    std::fs::create_dir_all(&ctx.state_dir).unwrap();
    let db = open(&ctx).unwrap();
    let mut store = Store {
        last_heartbeat_ms: 42,
        ..Default::default()
    };
    let change = store
        .update(
            "opencode",
            serde_json::json!({
                "id":"99",
                "cwd":"/proj",
                "status":{"sess":"busy"},
                "blocking":["sess"]
            }),
        )
        .unwrap();
    persist_change(&db, &store, &change).unwrap();
    store.on_server_start();
    persist_heartbeats(&db, &store).unwrap();
    drop(db);

    let loaded = load_from_path(&ctx).unwrap();
    assert_eq!(loaded.previous_heartbeat_ms, Some(42));
    let snap = &loaded.snapshots["opencode"]["99"];
    assert_eq!(snap.status["sess"], "busy");
    assert_eq!(snap.blocking, ["sess"]);
    assert_eq!(snap.cwd.as_deref(), Some("/proj"));
}

#[test]
fn load_skips_snapshots_from_incompatible_schema() {
    let root = tempdir().unwrap();
    let ctx = Context::for_test(root.path(), &root.path().join("agent-berth"));
    std::fs::create_dir_all(&ctx.state_dir).unwrap();
    let db = open(&ctx).unwrap();
    let txn = db.begin_write().unwrap();
    {
        let mut table = txn.open_table(SNAPSHOTS).unwrap();
        table
            .insert("plugin\0old", br#"{"status":"retired"}"#.as_slice())
            .unwrap();
        table
            .insert("plugin\0new", br#"{"cwd":"/proj"}"#.as_slice())
            .unwrap();
    }
    txn.commit().unwrap();

    let loaded = load(&db).unwrap();
    let bucket = &loaded.snapshots["plugin"];
    assert!(!bucket.contains_key("old"));
    assert_eq!(bucket["new"].cwd.as_deref(), Some("/proj"));

    persist_all(&db, &loaded).unwrap();
    drop(db);
    assert!(!load_from_path(&ctx).unwrap().snapshots["plugin"].contains_key("old"));
}

#[test]
fn persist_all_drops_pruned_entries() {
    let root = tempdir().unwrap();
    let ctx = Context::for_test(root.path(), &root.path().join("agent-berth"));
    std::fs::create_dir_all(&ctx.state_dir).unwrap();
    let db = open(&ctx).unwrap();
    let mut store = Store::default();
    store
        .update(
            "opencode",
            serde_json::json!({"id":"1","status":{"s":"busy"}}),
        )
        .unwrap();
    persist_all(&db, &store).unwrap();
    store.snapshots.clear();
    store.mark_removed("opencode", "s");
    persist_all(&db, &store).unwrap();
    drop(db);

    let loaded = load_from_path(&ctx).unwrap();
    assert!(loaded.snapshots.is_empty());
    assert!(loaded.is_removed("opencode", "s"));
    assert!(loaded.is_manual_removal("opencode", "s"));
}

#[test]
fn memos_persist_and_clear() {
    let root = tempdir().unwrap();
    let ctx = Context::for_test(root.path(), &root.path().join("agent-berth"));
    std::fs::create_dir_all(&ctx.state_dir).unwrap();
    let db = open(&ctx).unwrap();
    let mut store = Store::default();
    store
        .update(
            "claude",
            serde_json::json!({"session_id":"abc","hook_event_name":"UserPromptSubmit"}),
        )
        .unwrap();
    store.set_memo("claude", "abc", "investigate flaky CI");
    store.set_memo("claude", "ghost", "stale");
    store.prune(crate::store::now_ms(), crate::store::SESSION_RETENTION);
    persist_all(&db, &store).unwrap();
    drop(db);

    let loaded = load_from_path(&ctx).unwrap();
    assert_eq!(loaded.memo("claude", "abc"), Some("investigate flaky CI"));
    assert_eq!(loaded.memo("claude", "ghost"), None);
    let listed = loaded.listed();
    assert_eq!(listed[0].memo.as_deref(), Some("investigate flaky CI"));

    let db = open(&ctx).unwrap();
    persist_memo(&db, "claude", "abc", "").unwrap();
    assert!(load(&db).unwrap().memos.is_empty());
}

#[test]
fn set_memo_falls_back_to_direct_write_without_server() {
    let root = tempdir().unwrap();
    let ctx = Context::for_test(root.path(), &root.path().join("agent-berth"));
    std::fs::create_dir_all(&ctx.state_dir).unwrap();
    set_memo(&ctx, "claude", "abc", " note over\nlines ").unwrap();
    let loaded = load_from_path(&ctx).unwrap();
    assert_eq!(loaded.memo("claude", "abc"), Some("note over lines"));
    set_memo(&ctx, "claude", "abc", "  ").unwrap();
    assert!(load_from_path(&ctx).unwrap().memos.is_empty());
}

#[test]
fn migrates_legacy_json_once() {
    let root = tempdir().unwrap();
    let ctx = Context::for_test(root.path(), &root.path().join("agent-berth"));
    std::fs::create_dir_all(&ctx.state_dir).unwrap();
    let mut store = Store::default();
    store
        .update(
            "pi",
            serde_json::json!({
                "id":"1",
                "status":{"s":"idle"},
                "cwd":"/old"
            }),
        )
        .unwrap();
    std::fs::write(
        ctx.json_legacy_path(),
        serde_json::to_vec_pretty(&store).unwrap(),
    )
    .unwrap();
    let db = open(&ctx).unwrap();
    drop(db);
    assert!(!ctx.json_legacy_path().exists());
    let loaded = load_from_path(&ctx).unwrap();
    assert_eq!(loaded.snapshots["pi"]["1"].cwd.as_deref(), Some("/old"));
}

#[test]
fn turn_counters_survive_a_restart() {
    let root = tempdir().unwrap();
    let ctx = Context::for_test(root.path(), &root.path().join("agent-berth"));
    std::fs::create_dir_all(&ctx.state_dir).unwrap();
    let db = open(&ctx).unwrap();
    let mut store = Store::default();
    for event in ["UserPromptSubmit", "Stop"] {
        let change = store
            .update(
                "claude",
                serde_json::json!({"session_id":"h", "hook_event_name":event, "cwd":"/work"}),
            )
            .unwrap();
        persist_change(&db, &store, &change).unwrap();
    }
    for status in ["busy", "idle"] {
        let change = store
            .update("pi", serde_json::json!({"id":"p", "status":{"s":status}}))
            .unwrap();
        persist_change(&db, &store, &change).unwrap();
    }
    drop(db);

    let mut loaded = load_from_path(&ctx).unwrap();
    let hook = &loaded.hooks["claude"]["h"];
    assert_eq!((hook.turns_started, hook.turns_ended), (1, 1));
    assert_eq!(
        loaded.turns["pi"]["s"],
        TurnCounts {
            started: 1,
            ended: 1,
            busy: false
        }
    );
    let counts: Vec<(u64, u64)> = loaded
        .stored()
        .iter()
        .map(|session| (session.turns_started, session.turns_ended))
        .collect();
    assert_eq!(counts, [(1, 1), (1, 1)]);

    let db = open(&ctx).unwrap();
    loaded.turns.clear();
    persist_all(&db, &loaded).unwrap();
    drop(db);
    assert!(load_from_path(&ctx).unwrap().turns.is_empty());
}

#[test]
fn delegators_survive_a_restart_for_both_session_kinds() {
    let root = tempdir().unwrap();
    let ctx = Context::for_test(root.path(), &root.path().join("agent-berth"));
    std::fs::create_dir_all(&ctx.state_dir).unwrap();
    let db = open(&ctx).unwrap();
    let mut store = Store::default();
    let change = store
        .update(
            "claude",
            serde_json::json!({
                "session_id":"h", "hook_event_name":"UserPromptSubmit", "delegator":"boss12"
            }),
        )
        .unwrap();
    persist_change(&db, &store, &change).unwrap();
    let change = store
        .update(
            "pi",
            serde_json::json!({"id":"p", "status":{"s":"busy"}, "delegator":"boss12"}),
        )
        .unwrap();
    persist_change(&db, &store, &change).unwrap();
    drop(db);

    let mut loaded = load_from_path(&ctx).unwrap();
    assert!(
        loaded
            .stored()
            .iter()
            .all(|session| session.delegator.as_deref() == Some("boss12"))
    );
    let db = open(&ctx).unwrap();
    loaded.delegators.clear();
    persist_all(&db, &loaded).unwrap();
    drop(db);
    assert!(load_from_path(&ctx).unwrap().delegators.is_empty());
}

#[test]
fn noop_updates_produce_empty_batches_and_skip_redb_writes() {
    let root = tempdir().unwrap();
    let ctx = Context::for_test(root.path(), &root.path().join("agent-berth"));
    std::fs::create_dir_all(&ctx.state_dir).unwrap();
    let db = open(&ctx).unwrap();
    let mut store = Store::default();

    let change = store
        .update(
            "claude",
            serde_json::json!({"session_id":"s1","hook_event_name":"UserPromptSubmit","cwd":"/work"}),
        )
        .unwrap();
    persist_change(&db, &store, &change).unwrap();
    let snap = store
        .update(
            "omp",
            serde_json::json!({"id":"inst","cwd":"/work","status":{"p1":"busy"},"tabs":["p1"],"delegator":"d1"}),
        )
        .unwrap();
    persist_change(&db, &store, &snap).unwrap();

    let before = std::fs::metadata(ctx.db_path()).unwrap();
    let before_mtime = before.modified().unwrap();
    let before_len = before.len();
    std::thread::sleep(Duration::from_millis(20));

    // Ignored hook (Stop for unknown session) and repeated PreToolUse with same state.
    let ignored = store
        .update(
            "claude",
            serde_json::json!({"session_id":"unknown","hook_event_name":"Stop"}),
        )
        .unwrap();
    assert!(!ignored.has_persistent_changes());
    assert!(batch_for_change(&store, &ignored).is_empty());
    persist_change(&db, &store, &ignored).unwrap();

    let same_hook = store
        .update(
            "claude",
            serde_json::json!({"session_id":"s1","hook_event_name":"PreToolUse","cwd":"/work"}),
        )
        .unwrap();
    assert!(!same_hook.has_persistent_changes());
    persist_change(&db, &store, &same_hook).unwrap();

    let same_snap = store
        .update(
            "omp",
            serde_json::json!({"id":"inst","cwd":"/work","status":{"p1":"busy"},"tabs":["p1"],"delegator":"d1"}),
        )
        .unwrap();
    assert!(!same_snap.has_persistent_changes());
    persist_change(&db, &store, &same_snap).unwrap();

    let after = std::fs::metadata(ctx.db_path()).unwrap();
    assert_eq!(after.modified().unwrap(), before_mtime);
    assert_eq!(after.len(), before_len);
}

#[test]
fn incremental_snapshot_batch_only_includes_dirty_keys() {
    let mut store = Store::default();
    let first = store
        .update(
            "opencode",
            serde_json::json!({
                "id": "inst",
                "cwd": "/work",
                "status": {"s1": "busy", "s2": "idle"},
                "tabs": ["s1", "s2"],
                "delegator": "boss1"
            }),
        )
        .unwrap();
    let batch1 = batch_for_change(&store, &first);
    assert_eq!(batch1.snapshots_upsert.len(), 1);
    assert_eq!(batch1.hosted_upsert.len(), 1);
    assert_eq!(batch1.turns_upsert.len(), 2);
    assert_eq!(batch1.delegators_upsert.len(), 2);

    // Only s1 transitions busy -> idle; s2, hosted tabs, and delegators are unchanged.
    let second = store
        .update(
            "opencode",
            serde_json::json!({
                "id": "inst",
                "cwd": "/work",
                "status": {"s1": "idle", "s2": "idle"},
                "tabs": ["s1", "s2"],
                "delegator": "boss1"
            }),
        )
        .unwrap();
    let batch2 = batch_for_change(&store, &second);
    assert_eq!(batch2.snapshots_upsert.len(), 1);
    assert!(batch2.hosted_upsert.is_empty());
    assert_eq!(batch2.turns_upsert.len(), 1);
    assert_eq!(batch2.turns_upsert[0].0, "opencode\0s1");
    assert!(batch2.delegators_upsert.is_empty());
}

#[test]
fn prefix_range_hook_prune_preserves_other_providers_with_shared_prefix() {
    let root = tempdir().unwrap();
    let ctx = Context::for_test(root.path(), &root.path().join("agent-berth"));
    std::fs::create_dir_all(&ctx.state_dir).unwrap();
    let db = open(&ctx).unwrap();

    let seed = DbBatch {
        hooks_upsert: vec![
            ("omp\0stale".into(), AgentSession::default()),
            ("omp\0keep".into(), AgentSession::default()),
            ("omp2\0keep2".into(), AgentSession::default()),
            ("claude\0keepc".into(), AgentSession::default()),
        ],
        ..DbBatch::default()
    };
    commit_batch(&db, &seed).unwrap();

    let prune = DbBatch {
        hooks_prune_provider: Some(("omp".into(), BTreeSet::from(["keep".into()]))),
        ..DbBatch::default()
    };
    commit_batch(&db, &prune).unwrap();
    drop(db);

    let loaded = load_from_path(&ctx).unwrap();
    assert!(!loaded.hooks["omp"].contains_key("stale"));
    assert!(loaded.hooks["omp"].contains_key("keep"));
    assert!(loaded.hooks["omp2"].contains_key("keep2"));
    assert!(loaded.hooks["claude"].contains_key("keepc"));
}

#[test]
fn resumed_removal_is_cleared_atomically_on_next_report() {
    let root = tempdir().unwrap();
    let ctx = Context::for_test(root.path(), &root.path().join("agent-berth"));
    std::fs::create_dir_all(&ctx.state_dir).unwrap();
    let db = open(&ctx).unwrap();
    let mut store = Store::default();

    let change = store
        .update(
            "claude",
            serde_json::json!({"session_id":"s1","hook_event_name":"UserPromptSubmit","cwd":"/work"}),
        )
        .unwrap();
    persist_change(&db, &store, &change).unwrap();
    let packed = store.mark_resumed("claude", "s1");
    persist_removal(&db, "claude", "s1", packed).unwrap();

    // Even a same-state hook lifts the non-manual resume hide in redb.
    let next = store
        .update(
            "claude",
            serde_json::json!({"session_id":"s1","hook_event_name":"PreToolUse","cwd":"/work"}),
        )
        .unwrap();
    assert!(next.has_persistent_changes());
    persist_change(&db, &store, &next).unwrap();
    drop(db);

    let loaded = load_from_path(&ctx).unwrap();
    assert!(!loaded.is_removed("claude", "s1"));
}
