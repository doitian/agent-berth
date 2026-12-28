use super::*;
use crate::paths::Context;
use tempfile::tempdir;

#[test]
fn delegator_comes_from_the_hook_environment_unless_explicit_or_empty() {
    let mut payload = serde_json::json!({});
    enrich_delegator(&mut payload, Some("boss12"));
    assert_eq!(payload["delegator"], "boss12");
    let mut payload = serde_json::json!({"delegator":"explicit"});
    enrich_delegator(&mut payload, Some("boss12"));
    assert_eq!(payload["delegator"], "explicit");
    for environment in [None, Some("")] {
        let mut payload = serde_json::json!({});
        enrich_delegator(&mut payload, environment);
        assert!(payload.get("delegator").is_none());
    }
    let mut payload = Value::Null;
    enrich_delegator(&mut payload, Some("boss12"));
    assert!(payload.is_null());
}

#[test]
fn ipc_failure_is_success() {
    let root = tempdir().unwrap();
    let ctx = Context::for_test(root.path(), &root.path().join("agent-berth"));
    send_payload(
        &ctx,
        "claude".into(),
        serde_json::json!({"session_id":"s","hook_event_name":"Stop"}),
    )
    .unwrap();
}

#[test]
fn trim_hook_payload_drops_bulky_fields_and_preserves_plugin_snapshots() {
    let huge = "x".repeat(2 * 1024 * 1024);
    let mut hook = serde_json::json!({
        "session_id": "s1",
        "hook_event_name": "PostToolUse",
        "approvals_reviewer": "auto_review",
        "cwd": "/work",
        "tool_name": "Read",
        "tool_input": {"content": huge},
        "tool_response": {"output": huge},
        "toolCall": {"name": "ask_user", "arguments": huge},
        "background_tasks": [{"status": "running", "logs": huge}],
        "lastUserInput": huge,
        "extra_blob": huge,
    });
    trim_hook_payload(&mut hook);
    assert!(hook.get("tool_input").is_none());
    assert!(hook.get("tool_response").is_none());
    assert!(hook.get("extra_blob").is_none());
    assert_eq!(hook["approvals_reviewer"], "auto_review");
    assert_eq!(hook["toolCall"], serde_json::json!({"name": "ask_user"}));
    assert_eq!(
        hook["background_tasks"],
        serde_json::json!([{"status": "running"}])
    );
    assert!(hook["lastUserInput"].as_str().unwrap().len() <= MAX_HOOK_TEXT_BYTES);
    assert!(serde_json::to_vec(&hook).unwrap().len() < ipc::MAX_REQUEST_BYTES);

    // Non-hook plugin snapshots must not be stripped.
    let mut snap = serde_json::json!({
        "id": "inst",
        "status": {"s1": "busy"},
        "blocking": ["s1"],
        "titles": {"s1": "Hello"},
        "tabs": ["s1"],
    });
    let expected = snap.clone();
    trim_hook_payload(&mut snap);
    assert_eq!(snap, expected);
}
