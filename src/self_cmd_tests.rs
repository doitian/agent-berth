use super::*;
use crate::host::Host;

fn env_of<'a>(pairs: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |name| {
        pairs
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.to_string())
    }
}

#[test]
fn env_identity_uses_the_provider_session_variable() {
    let this = from_env(env_of(&[("PI_SESSION_ID", "abc123")])).unwrap();
    assert_eq!(this.provider, "pi");
    assert_eq!(this.session_id, "abc123");
    assert_eq!(
        providers::lookup("pi").unwrap().session_env(),
        Some("PI_SESSION_ID")
    );
    assert_eq!(
        providers::lookup("omp").unwrap().session_env(),
        Some("PI_SESSION_ID")
    );
}

#[test]
fn env_identity_detects_omp_and_pi_from_session_file_and_agent_dirs() {
    for pairs in [
        &[
            ("PI_SESSION_ID", "abc123"),
            (
                "PI_SESSION_FILE",
                "/Users/me/.omp/agent/sessions/--work--/2026_abc123.jsonl",
            ),
        ][..],
        &[
            ("PI_SESSION_ID", "abc123"),
            (
                "PI_SESSION_FILE",
                r"C:\Users\me\.omp\agent\sessions\--work--\2026_abc123.jsonl",
            ),
        ],
        &[
            ("PI_SESSION_ID", "abc123"),
            (
                "PI_SESSION_FILE",
                "/tmp/sandbox/omp/sessions/2026_abc123.jsonl",
            ),
        ],
        &[
            ("PI_SESSION_ID", "abc123"),
            ("OMP_CODING_AGENT_DIR", "/custom/agent-home"),
            (
                "PI_SESSION_FILE",
                "/custom/agent-home/sessions/--work--/2026_abc123.jsonl",
            ),
        ],
    ] {
        let this = from_env(env_of(pairs)).unwrap();
        assert_eq!(this.provider, "omp", "{pairs:?}");
        assert_eq!(this.session_id, "abc123");
    }

    for pairs in [
        &[
            ("PI_SESSION_ID", "abc123"),
            (
                "PI_SESSION_FILE",
                "/Users/me/.pi/agent/sessions/--tmp-agent-berth-omp--/2026_abc123.jsonl",
            ),
        ][..],
        &[
            ("PI_SESSION_ID", "abc123"),
            ("PI_CODING_AGENT_DIR", "/custom/pi-home"),
            ("OMP_CODING_AGENT_DIR", "/custom/omp-home"),
            (
                "PI_SESSION_FILE",
                "/custom/pi-home/sessions/--work--/2026_abc123.jsonl",
            ),
        ],
    ] {
        let this = from_env(env_of(pairs)).unwrap();
        assert_eq!(this.provider, "pi", "{pairs:?}");
        assert_eq!(this.session_id, "abc123");
    }
}

#[test]
fn stored_sessions_disambiguate_inconclusive_pi_session_id() {
    let omp_only = [session("omp", "shared", 1, 1)];
    assert_eq!(disambiguate_pi_stored(&omp_only, "shared"), "omp");
    assert_eq!(disambiguate_pi_stored(&omp_only, "missing"), "pi");

    let pi_only = [session("pi", "shared", 1, 1)];
    assert_eq!(disambiguate_pi_stored(&pi_only, "shared"), "pi");

    let both = [
        session("omp", "shared", 1, 1),
        session("pi", "shared", 2, 2),
    ];
    assert_eq!(disambiguate_pi_stored(&both, "shared"), "pi");
}

#[test]
fn env_identity_reads_claude_code_session_id() {
    let this = from_env(env_of(&[(
        "CLAUDE_CODE_SESSION_ID",
        "83844ac0-e963-46b0-9c67-c1b43aacd29c",
    )]))
    .unwrap();
    assert_eq!(this.provider, "claude");
    assert_eq!(this.session_id, "83844ac0-e963-46b0-9c67-c1b43aacd29c");
    assert_eq!(
        providers::lookup("claude").unwrap().session_env(),
        Some("CLAUDE_CODE_SESSION_ID")
    );
}

#[test]
fn env_identity_reads_antigravity_conversation_id() {
    let this = from_env(env_of(&[(
        "ANTIGRAVITY_CONVERSATION_ID",
        "79457c80-ce15-4f23-a00f-9ce3e6a9fa5f",
    )]))
    .unwrap();
    assert_eq!(this.provider, "agy");
    assert_eq!(this.session_id, "79457c80-ce15-4f23-a00f-9ce3e6a9fa5f");
    assert_eq!(
        providers::lookup("agy").unwrap().session_env(),
        Some("ANTIGRAVITY_CONVERSATION_ID")
    );
}

#[test]
fn env_identity_ignores_missing_and_empty_variables() {
    assert!(from_env(env_of(&[])).is_none());
    assert!(from_env(env_of(&[("TMUX_PANE", "%7")])).is_none());
    assert!(from_env(env_of(&[("PI_SESSION_ID", "")])).is_none());
    assert!(from_env(env_of(&[("CLAUDE_CODE_SESSION_ID", "")])).is_none());
}

fn session(provider: &str, id: &str, pid: u32, created_ms: u64) -> ListedSession {
    serde_json::from_value(serde_json::json!({
        "provider": provider, "session_id": id, "status": "running", "source": "cli",
        "cwd": "/work", "cmdline": [provider], "pid": pid, "created_ms": created_ms,
        "last_report_ms": created_ms, "kind": "hook"
    }))
    .unwrap()
}

fn pane(id: &str, pid: u32) -> Pane {
    Pane {
        id: id.into(),
        pid,
        session: "dev".into(),
        window: "0".into(),
        window_name: "agent".into(),
        path: "/work".into(),
        host: Host::Tmux,
    }
}

#[test]
fn pane_identity_picks_only_the_session_the_pane_shows() {
    let me = std::process::id();
    let panes = [pane("%1", me), pane("%2", 1)];
    let sessions = [
        session("claude", "shown", me, 1),
        session("codex", "dead", 1, 2),
    ];
    let showing = in_pane(&sessions, &panes, "%1");
    assert_eq!(showing.len(), 1);
    assert_eq!(showing[0].provider, "claude");
    assert_eq!(showing[0].session_id, "shown");
    assert!(in_pane(&sessions, &panes, "%9").is_empty());
}

#[test]
fn pane_identity_reports_every_matching_session_newest_first() {
    let me = std::process::id();
    let panes = [pane("%1", me)];
    let sessions = [
        session("claude", "old", me, 1),
        session("claude", "new", me, 2),
    ];
    let showing = in_pane(&sessions, &panes, "%1");
    let ids: Vec<&str> = showing
        .iter()
        .map(|this| this.session_id.as_str())
        .collect();
    assert_eq!(ids, ["new", "old"]);
}
