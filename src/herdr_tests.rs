use super::*;

/// Real `terminal.list` facts, trimmed to the fields the mapping reads:
/// a live agent terminal, a live shell, and a finished one.
const LISTED: &str = r#"{
  "hidden_finished": 1,
  "machines": [],
  "terminals": [
    {
      "address": "t14", "argv": ["/usr/bin/zsh"], "created_ms": 1796821281659,
      "cwd": "/home/ian/codebase/application-icons", "exit_code": null,
      "finished_ms": null,
      "foreground": {"argv": ["pi"], "cwd": "/home/ian/codebase/agent-berth", "name": "pi", "pid": 1400433},
      "labels": {}, "name": null, "parent": null, "pid": 1399353,
      "state": "live", "status": {"app": "pi", "state": "working"},
      "title": "π - agent-berth", "turn": 0
    },
    {
      "address": "t3", "argv": ["/usr/bin/zsh"], "created_ms": 1796820537123,
      "cwd": "/home/ian/codebase/application-icons", "exit_code": null,
      "finished_ms": null,
      "foreground": {"argv": ["/usr/bin/zsh"], "cwd": "/home/ian/codebase/gradual-platform", "name": "zsh", "pid": 1357423},
      "labels": {}, "name": null, "parent": null, "pid": 1357422,
      "state": "live", "status": null, "title": "", "turn": 0
    },
    {
      "address": "t15", "argv": ["env", "BERTH_PROBE=1", "sleep", "60"],
      "created_ms": 1796821582242, "cwd": "/tmp", "exit_code": null,
      "finished_ms": 1796821583287, "foreground": null,
      "labels": {}, "name": "berth-probe", "parent": null, "pid": 1416932,
      "state": "finished", "status": null, "title": "", "turn": 0
    },
    {
      "address": "vps/t7", "argv": ["zsh"], "created_ms": 1,
      "cwd": "/home/ian", "finished_ms": null, "foreground": null,
      "name": null, "pid": 999, "state": "live", "title": ""
    }
  ]
}"#;

fn panes() -> Vec<Pane> {
    parse_list(serde_json::from_str(LISTED).unwrap()).unwrap()
}

#[test]
fn live_local_terminals_map_to_panes() {
    let panes = panes();
    assert_eq!(panes.len(), 2);
    let agent = &panes[0];
    assert_eq!(agent.id, "t14");
    assert_eq!(agent.pid, 1399353);
    assert_eq!(agent.session, "herdr");
    assert_eq!(agent.window_name, "π - agent-berth");
    assert_eq!(agent.path, "/home/ian/codebase/agent-berth");
    assert_eq!(agent.host, Host::Herdr);
}

#[test]
fn finished_and_remote_terminals_are_left_out() {
    let panes = panes();
    let ids: Vec<&str> = panes.iter().map(|pane| pane.id.as_str()).collect();
    assert!(!ids.contains(&"t15"));
    assert!(!ids.contains(&"vps/t7"));
}

#[test]
fn window_name_falls_back_to_foreground_then_address() {
    let panes = panes();
    assert_eq!(panes[1].window_name, "zsh");
    let mut value: serde_json::Value = serde_json::from_str(LISTED).unwrap();
    value["terminals"][1]["foreground"] = serde_json::Value::Null;
    let panes = parse_list(value).unwrap();
    assert_eq!(panes[1].window_name, "t3");
    assert_eq!(panes[1].path, "/home/ian/codebase/application-icons");
}

#[test]
fn named_terminal_uses_its_name_over_the_foreground() {
    let mut value: serde_json::Value = serde_json::from_str(LISTED).unwrap();
    value["terminals"][1]["name"] = serde_json::json!("reviewer");
    let panes = parse_list(value).unwrap();
    assert_eq!(panes[1].window_name, "reviewer");
}

#[test]
fn host_of_id_reads_the_pane_id_shape() {
    assert_eq!(Host::of_id("%14"), Host::Tmux);
    assert_eq!(Host::of_id("t14"), Host::Herdr);
    assert_eq!(Host::of_id("reviewer"), Host::Herdr);
    assert_eq!(Host::of_id("vps/t7"), Host::Herdr);
}

#[test]
fn terminal_names_fit_hc_rules_and_leave_suffix_room() {
    assert_eq!(terminal_name("claude"), "claude");
    assert_eq!(terminal_name("Claude-Ab12Cd34"), "claude-ab12cd34");
    assert_eq!(terminal_name("my agent.app"), "my-agent-app");
    assert_eq!(terminal_name(""), "agent");
    assert!(terminal_name(&"x".repeat(60)).len() <= 28);
}

#[cfg(unix)]
#[test]
fn socket_path_prefers_hc_socket_then_config_then_runtime() {
    let state = PathBuf::from("/state");
    let runtime = Some(PathBuf::from("/run"));
    assert_eq!(
        socket_path(
            Some("/env.sock".into()),
            Some("/cfg.sock".into()),
            "default",
            runtime.clone(),
            state.clone()
        ),
        PathBuf::from("/env.sock")
    );
    assert_eq!(
        socket_path(
            None,
            Some("/cfg.sock".into()),
            "default",
            runtime.clone(),
            state.clone()
        ),
        PathBuf::from("/cfg.sock")
    );
    assert_eq!(
        socket_path(None, None, "default", runtime, state.clone()),
        PathBuf::from("/run/herdr-core/default.sock")
    );
}

#[cfg(unix)]
#[test]
fn socket_path_names_the_session_and_falls_back_to_state() {
    let state = PathBuf::from("/state");
    assert_eq!(
        socket_path(
            None,
            None,
            "work",
            Some(PathBuf::from("/run")),
            state.clone()
        ),
        PathBuf::from("/run/herdr-core/work.sock")
    );
    // No runtime dir (macOS, some ssh logins): beside the state, like hc.
    assert_eq!(
        socket_path(None, None, "default", None, state),
        PathBuf::from("/state/herdr-core/default/default.sock")
    );
}

#[cfg(unix)]
#[test]
fn config_socket_reads_the_one_top_level_key() {
    assert_eq!(
        config_socket_from("notes = false\nsocket = \"/tmp/hc.sock\" # comment\n"),
        Some(PathBuf::from("/tmp/hc.sock"))
    );
    assert_eq!(
        config_socket_from("socket = '/tmp/hc.sock'\n"),
        Some(PathBuf::from("/tmp/hc.sock"))
    );
    assert_eq!(config_socket_from("socket_other = \"/x\"\n"), None);
    assert_eq!(config_socket_from("shell = [\"nu\"]\n"), None);
}
