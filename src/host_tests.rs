use super::*;

#[test]
fn explicit_request_wins_over_the_enclosing_host() {
    assert_eq!(choose(Some("tmux"), false, true).unwrap(), Host::Tmux);
    assert_eq!(choose(Some("herdr"), true, false).unwrap(), Host::Herdr);
}

#[test]
fn unknown_request_is_refused() {
    assert!(choose(Some("screen"), false, false).is_err());
}

#[test]
fn enclosing_host_is_detected_tmux_first() {
    assert_eq!(choose(None, true, true).unwrap(), Host::Tmux);
    assert_eq!(choose(None, false, true).unwrap(), Host::Herdr);
    assert_eq!(choose(None, true, false).unwrap(), Host::Tmux);
    assert_eq!(choose(None, false, false).unwrap(), Host::Tmux);
}

#[cfg(not(windows))]
#[test]
fn preview_command_dispatches_on_the_pane_id() {
    let command = preview_command();
    assert!(command.starts_with("case {1} in %*)"));
    assert!(command.contains("herdr-core read {1}"));
    assert!(command.contains("capture-pane"));
}
