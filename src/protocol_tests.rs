use super::*;

#[test]
fn request_response_roundtrip() {
    let notify = Request::Notify {
        provider: "claude".into(),
        payload: serde_json::json!({"session_id":"s"}),
        persistent: false,
    };
    let text = serde_json::to_string(&notify).unwrap();
    assert!(!text.contains("persistent"));
    let back: Request = serde_json::from_str(&text).unwrap();
    assert!(matches!(
        back,
        Request::Notify {
            provider,
            persistent: false,
            ..
        } if provider == "claude"
    ));

    let persistent = Request::Notify {
        provider: "omp".into(),
        payload: serde_json::json!({"id":"1","status":{}}),
        persistent: true,
    };
    let text = serde_json::to_string(&persistent).unwrap();
    assert!(text.contains("\"persistent\":true"));
    let back: Request = serde_json::from_str(&text).unwrap();
    assert!(matches!(
        back,
        Request::Notify {
            provider,
            persistent: true,
            ..
        } if provider == "omp"
    ));

    let list = Request::List {
        resumable: true,
        idle_ms: Some(1200),
    };
    let text = serde_json::to_string(&list).unwrap();
    assert!(text.contains("list"));
    let back: Request = serde_json::from_str(&text).unwrap();
    assert!(matches!(
        back,
        Request::List {
            resumable: true,
            idle_ms: Some(1200)
        }
    ));

    let all = serde_json::to_string(&Request::ListAll).unwrap();
    assert!(all.contains("list_all"));
    assert!(matches!(
        serde_json::from_str(&all).unwrap(),
        Request::ListAll
    ));

    let stats = serde_json::to_string(&Request::Stats).unwrap();
    assert!(stats.contains("stats"));
    assert!(matches!(
        serde_json::from_str(&stats).unwrap(),
        Request::Stats
    ));

    let response = serde_json::to_string(&Response::stats(vec![ProviderStats {
        provider: "claude".into(),
        running: 1,
        waiting: 0,
        idle: 2,
        done: 0,
        total: 3,
    }]))
    .unwrap();
    let parsed: Response = serde_json::from_str(&response).unwrap();
    assert!(matches!(
        parsed,
        Response::Ok {
            stats: Some(stats),
            ..
        } if stats[0].provider == "claude" && stats[0].running == 1 && stats[0].total == 3
    ));

    let remove = Request::Remove {
        provider: "claude".into(),
        session_id: "s".into(),
        manual: true,
    };
    let text = serde_json::to_string(&remove).unwrap();
    assert!(matches!(
        serde_json::from_str(&text).unwrap(),
        Request::Remove { provider, session_id, manual }
            if provider == "claude" && session_id == "s" && manual
    ));
    let legacy: Request =
        serde_json::from_str(r#"{"op":"remove","provider":"claude","session_id":"s"}"#).unwrap();
    assert!(matches!(legacy, Request::Remove { manual: false, .. }));

    let memo = Request::Memo {
        provider: "claude".into(),
        session_id: "s".into(),
        memo: "note".into(),
    };
    let text = serde_json::to_string(&memo).unwrap();
    assert!(text.contains("memo"));
    assert!(matches!(
        serde_json::from_str(&text).unwrap(),
        Request::Memo {
            provider,
            session_id,
            memo
        } if provider == "claude" && session_id == "s" && memo == "note"
    ));

    let ok = serde_json::to_string(&Response::ok()).unwrap();
    let parsed: Response = serde_json::from_str(&ok).unwrap();
    assert!(matches!(parsed, Response::Ok { sessions: None, .. }));

    let watch = Request::Watch {
        since: Some(42),
        timeout_ms: Some(5000),
    };
    let text = serde_json::to_string(&watch).unwrap();
    assert!(text.contains("\"op\":\"watch\""));
    assert!(matches!(
        serde_json::from_str(&text).unwrap(),
        Request::Watch {
            since: Some(42),
            timeout_ms: Some(5000)
        }
    ));

    let watched = serde_json::to_string(&Response::watched(43, true)).unwrap();
    assert!(matches!(
        serde_json::from_str(&watched).unwrap(),
        Response::Ok {
            seq: Some(43),
            changed: Some(true),
            ..
        }
    ));

    let with_seq = serde_json::to_string(&Response::sessions_at(Vec::new(), 7)).unwrap();
    assert!(matches!(
        serde_json::from_str(&with_seq).unwrap(),
        Response::Ok {
            sessions: Some(_),
            seq: Some(7),
            changed: None,
            ..
        }
    ));
}
