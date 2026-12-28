use super::*;
use crate::host::Host;
use crate::status::{AgentStatus, Source};
use crate::store::SessionKind;
use std::path::Path;

fn ctx() -> AppContext {
    AppContext::for_test(Path::new("/tmp"), Path::new("/tmp/agent-berth"))
}

fn listed() -> ListedSession {
    ListedSession {
        provider: "pi".into(),
        session_id: "abc".into(),
        status: AgentStatus::Running,
        source: Source::Cli,
        cwd: None,
        cmdline: Vec::new(),
        pid: Some(std::process::id()),
        created_ms: 0,
        last_report_ms: 0,
        kind: SessionKind::Hook,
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

fn terminal(id: &str, pid: u32, path: &str) -> Pane {
    Pane {
        id: id.into(),
        pid,
        session: "herdr".into(),
        window: id.into(),
        window_name: "agent".into(),
        path: path.into(),
        host: Host::Herdr,
    }
}

#[test]
fn hosts_the_terminal_the_session_descends_from() {
    let me = std::process::id();
    let hub = Herdr::with_panes(vec![
        terminal("t1", me, "/work"),
        terminal("t2", 1, "/other"),
    ]);
    assert!(hub.hosts(&listed()));
    let mut ended = listed();
    ended.pid = Some(u32::MAX);
    assert!(!hub.hosts(&ended));
}

#[test]
fn preview_shows_the_pane_of_a_hosted_session() {
    let me = std::process::id();
    let hub = Herdr::with_panes(vec![terminal("t1", me, "/work")]);
    let session = listed();
    assert_eq!(
        hub.preview(&ctx(), &session),
        Some(Preview::Pane(terminal("t1", me, "/work")))
    );
}

#[test]
fn desktop_sessions_are_never_hosted() {
    let me = std::process::id();
    let hub = Herdr::with_panes(vec![terminal("t1", me, "/work")]);
    let mut session = listed();
    session.source = Source::Desktop;
    assert!(!hub.hosts(&session));
}

#[test]
fn focus_without_a_terminal_reports_it() {
    let hub = Herdr::with_panes(Vec::new());
    let error = hub.focus(&ctx(), &listed()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "selected session is not in a herdr terminal"
    );
}

#[test]
fn send_refuses_a_session_with_no_live_process() {
    let me = std::process::id();
    let hub = Herdr::with_panes(vec![terminal("t1", me, "/work")]);
    let mut session = listed();
    session.pid = Some(u32::MAX);
    let error = hub.send(&session, "hello").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("has no command to receive a message"),
        "{error}"
    );
}

#[test]
fn located_hands_a_live_session_its_herdr_terminal() {
    let session = listed();
    let pane = terminal("t1", std::process::id(), "/work");
    let hub = crate::hubs::located(&session, Some(pane.clone()), true);
    assert!(hub.hosts(&session));
    assert_eq!(hub.preview(&ctx(), &session), Some(Preview::Pane(pane)));
}

#[test]
fn located_keeps_a_dead_session_out_of_herdr_terminals() {
    let session = ListedSession {
        pid: None,
        ..listed()
    };
    let hub = crate::hubs::located(&session, Some(terminal("t1", 1, "/work")), true);
    assert!(!hub.hosts(&session));
    assert_eq!(hub.preview(&ctx(), &session), None);
}

#[test]
fn located_never_hosts_a_desktop_session() {
    let session = ListedSession {
        source: Source::Desktop,
        ..listed()
    };
    let hub = crate::hubs::located(&session, Some(terminal("t1", 1, "/work")), true);
    assert!(!hub.hosts(&session));
}

#[test]
fn located_hands_a_tmux_pane_to_the_tmux_hub() {
    let session = listed();
    let pane = Pane {
        host: Host::Tmux,
        ..terminal("%1", std::process::id(), "/work")
    };
    let hub = crate::hubs::located(&session, Some(pane.clone()), false);
    assert!(hub.hosts(&session));
    assert_eq!(hub.preview(&ctx(), &session), None);
}
