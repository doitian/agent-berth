use super::*;
use crate::host::Host;
use crate::store::SessionKind;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

fn listed(provider: &str, session_id: &str, title: Option<&str>) -> ListedSession {
    ListedSession {
        provider: provider.into(),
        session_id: session_id.into(),
        status: AgentStatus::Running,
        source: Source::Cli,
        cwd: Some("/tmp/project".into()),
        cmdline: Vec::new(),
        pid: Some(1),
        created_ms: 0,
        last_report_ms: 0,
        kind: SessionKind::Hook,
        parent_id: None,
        transcript_path: None,
        exited: false,
        title: title.map(str::to_string),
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

fn refreshed(sessions: Vec<ListedSession>) -> Refreshed {
    Refreshed {
        sessions,
        panes: Vec::new(),
        processes: process::Table::default(),
        branches: HashMap::new(),
    }
}

fn test_ctx() -> Context {
    Context::for_test(
        Path::new("/berth-test"),
        Path::new("/berth-test/agent-berth"),
    )
}

/// Where a focus effect lands, judged by what its hub does for the session.
#[derive(Debug, PartialEq)]
enum Target {
    Tmux,
    /// The hub does not host the session; desktop sessions open their app.
    Unhosted,
}

fn focus_target(_app: &App, effect: Effect) -> (Box<ListedSession>, Target) {
    let Effect::Focus { session, hub } = effect else {
        panic!("expected a focus effect, got {effect:?}");
    };
    let target = if hub.hosts(&session) {
        Target::Tmux
    } else {
        Target::Unhosted
    };
    (session, target)
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn char_key(ch: char) -> KeyEvent {
    key(KeyCode::Char(ch))
}

fn shift_char_key(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::SHIFT)
}

fn app_with_sessions() -> App {
    let mut app = App::new(&test_ctx());
    app.sessions = vec![
        listed("claude", "abc", Some("Fix attach")),
        listed("codex", "def", Some("Write docs")),
        listed("pi", "ghi", None),
    ];
    app
}

#[test]
fn details_color_status_and_branch() {
    for status in [
        AgentStatus::Running,
        AgentStatus::Waiting,
        AgentStatus::Idle,
        AgentStatus::Done,
    ] {
        let mut app = app_with_sessions();
        app.sessions[0].status = status;
        app.branch = Some("main".into());
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20)).unwrap();
        terminal
            .draw(|frame| render_details(frame, &app, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(10, 4)].symbol(), &status.as_str()[..1]);
        assert_eq!(buffer[(10, 4)].fg, status_style(status).fg.unwrap());
        assert_eq!(buffer[(10, 8)].symbol(), "m");
        assert_eq!(buffer[(10, 8)].fg, latte::GREEN);
    }
}

#[test]
fn details_color_git_status_symbols_independently() {
    let mut app = app_with_sessions();
    app.git = Some(git::RepoInfo {
        branch: "main".into(),
        status: git::RepoStatus {
            conflicted: true,
            stashed: true,
            deleted: true,
            renamed: true,
            modified: true,
            staged: true,
            untracked: true,
            tracking: Some((2, 1)),
        },
        github: None,
    });
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20)).unwrap();
    terminal
        .draw(|frame| render_details(frame, &app, frame.area()))
        .unwrap();
    let buffer = terminal.backend().buffer();
    for (offset, symbol, color, bold) in [
        (0, "m", latte::GREEN, false),
        (5, "[", latte::SURFACE2, true),
        (6, "!", latte::RED, false),
        (7, "$", latte::RED, true),
        (8, "✘", latte::RED, true),
        (9, "»", latte::YELLOW, true),
        (10, "!", latte::YELLOW, true),
        (11, "+", latte::GREEN, true),
        (12, "?", latte::RED, true),
        (13, "↕", latte::RED, true),
        (14, "]", latte::SURFACE2, true),
    ] {
        let cell = &buffer[(10 + offset, 8)];
        assert_eq!(cell.symbol(), symbol);
        assert_eq!(cell.fg, color, "{symbol}");
        assert_eq!(cell.modifier.contains(Modifier::BOLD), bold, "{symbol}");
    }
}

#[test]
fn branch_tracking_symbols_match_starship_overrides() {
    for (tracking, expected) in [
        (None, "main"),
        (Some((0, 0)), "main [≡]"),
        (Some((2, 0)), "main [↑]"),
        (Some((0, 1)), "main [↓]"),
        (Some((2, 1)), "main [↕]"),
    ] {
        let status = git::RepoStatus {
            tracking,
            ..git::RepoStatus::default()
        };
        let spans = branch_spans("main", Some(&status));
        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text, expected);
    }
    let spans = branch_spans("feature/!+", None);
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].content, "feature/!+");
}

#[test]
fn preview_preserves_ansi_colors_attributes_and_resets() {
    let mut app = App::new(&test_ctx());
    app.preview = Some(
        "\x1b[31;1mR\x1b[0mN\x1b[38;5;123;48;5;234mI\x1b[0m\x1b[38;2;12;34;56;48;2;65;43;21mT\x1b[0m".into(),
    );
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 5)).unwrap();
    terminal
        .draw(|frame| {
            frame.render_widget(
                Block::default().style(Style::default().fg(latte::TEXT).bg(latte::BASE)),
                frame.area(),
            );
            render_preview(frame, &app, frame.area());
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    assert_eq!(buffer[(1, 1)].symbol(), "R");
    assert_eq!(buffer[(1, 1)].fg, Color::Red);
    assert!(buffer[(1, 1)].modifier.contains(Modifier::BOLD));
    assert_eq!(buffer[(2, 1)].symbol(), "N");
    assert_eq!(buffer[(2, 1)].fg, Color::Reset);
    assert_eq!(buffer[(2, 1)].bg, Color::Reset);
    assert!(!buffer[(2, 1)].modifier.contains(Modifier::BOLD));
    assert_eq!(buffer[(3, 1)].symbol(), "I");
    assert_eq!(buffer[(3, 1)].fg, Color::Indexed(123));
    assert_eq!(buffer[(3, 1)].bg, Color::Indexed(234));
    assert_eq!(buffer[(4, 1)].symbol(), "T");
    assert_eq!(buffer[(4, 1)].fg, Color::Rgb(12, 34, 56));
    assert_eq!(buffer[(4, 1)].bg, Color::Rgb(65, 43, 21));
    assert_eq!(buffer[(0, 0)].bg, latte::BASE);
}

#[test]
fn preview_keeps_colors_when_scrolled_to_bottom() {
    let mut app = App::new(&test_ctx());
    app.preview = Some("hidden\n\x1b[32mgreen\nlast\x1b[0m".into());
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(20, 4)).unwrap();
    terminal
        .draw(|frame| render_preview(frame, &app, frame.area()))
        .unwrap();
    let buffer = terminal.backend().buffer();
    assert_eq!(buffer[(1, 1)].symbol(), "g");
    assert_eq!(buffer[(1, 2)].symbol(), "l");
    assert_eq!(buffer[(1, 1)].fg, Color::Green);
    assert_eq!(buffer[(1, 2)].fg, Color::Green);
}

#[test]
fn details_show_combined_branch_status_with_branch_only_fallback() {
    let mut app = app_with_sessions();
    app.branch = Some("main".into());
    app.git = Some(git::RepoInfo {
        branch: "main".into(),
        status: git::RepoStatus {
            modified: true,
            tracking: Some((2, 1)),
            ..git::RepoStatus::default()
        },
        github: Some("owner/repo".into()),
    });
    for expected in ["branch   main [!↕]", "branch   main", "branch   -"] {
        let backend = ratatui::backend::TestBackend::new(80, 20);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render_details(frame, &app, frame.area()))
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains(expected), "{text}");
        assert_eq!(
            text.matches("main").count(),
            usize::from(app.branch.is_some())
        );
        assert!(!text.contains("git      "), "{text}");
        if app.git.is_some() {
            assert!(text.contains("repo     owner/repo"), "{text}");
            app.git = None;
        } else {
            app.branch = None;
        }
    }
}

#[test]
fn starts_on_active_view() {
    let app = App::new(&test_ctx());
    assert_eq!(app.view, View::Active);
    assert_eq!(app.sort, Sort::Created);
    assert_eq!(app.input, Input::Normal);
    assert!(!app.idle_enabled);
}

#[test]
fn jk_navigates_and_clamps() {
    let mut app = app_with_sessions();
    assert_eq!(app.selected, 0);
    app.handle_key(char_key('j'));
    assert_eq!(app.selected, 1);
    app.handle_key(char_key('k'));
    assert_eq!(app.selected, 0);
    app.handle_key(char_key('k'));
    assert_eq!(app.selected, 0);
    app.handle_key(char_key('j'));
    app.handle_key(char_key('j'));
    app.handle_key(char_key('j'));
    assert_eq!(app.selected, 2);
}

#[test]
fn ga_gr_switch_views() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('g'));
    assert_eq!(app.pending, Some(Pending::G));
    app.handle_key(char_key('r'));
    assert_eq!(app.view, View::Resumable);
    assert!(app.dirty);
    app.dirty = false;
    app.handle_key(char_key('g'));
    app.handle_key(char_key('a'));
    assert_eq!(app.view, View::Active);
    assert!(app.dirty);
}

#[test]
fn pending_g_is_cancelled_by_other_keys() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('g'));
    app.handle_key(char_key('x'));
    assert_eq!(app.pending, None);
    assert_eq!(app.view, View::Active);
}

#[test]
fn space_gg_opens_lazygit_in_session_cwd() {
    let mut app = app_with_sessions();
    app.handle_key(char_key(' '));
    assert_eq!(app.pending, Some(Pending::Space));
    app.handle_key(char_key('g'));
    assert_eq!(app.pending, Some(Pending::SpaceG));
    match app.handle_key(char_key('g')) {
        Effect::Lazygit(cwd) => assert_eq!(cwd, PathBuf::from("/tmp/project")),
        _ => panic!("expected lazygit effect"),
    }
    assert_eq!(app.pending, None);
}

#[test]
fn space_g_followed_by_other_key_cancels() {
    let mut app = app_with_sessions();
    app.handle_key(char_key(' '));
    app.handle_key(char_key('g'));
    assert!(matches!(app.handle_key(char_key('x')), Effect::None));
    assert_eq!(app.pending, None);
}

#[test]
fn space_gg_without_cwd_shows_message() {
    let mut app = app_with_sessions();
    app.sessions[0].cwd = None;
    app.handle_key(char_key(' '));
    app.handle_key(char_key('g'));
    assert!(matches!(app.handle_key(char_key('g')), Effect::None));
    assert!(app.message.is_some());
}

#[test]
fn br_browses_repo_and_bp_browses_pr() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('b'));
    assert_eq!(app.pending, Some(Pending::B));
    match app.handle_key(char_key('r')) {
        Effect::Browse(cwd, Browse::Repo) => assert_eq!(cwd, PathBuf::from("/tmp/project")),
        _ => panic!("expected repo browse effect"),
    }
    app.handle_key(char_key('b'));
    match app.handle_key(char_key('p')) {
        Effect::Browse(cwd, Browse::Pr) => assert_eq!(cwd, PathBuf::from("/tmp/project")),
        _ => panic!("expected pr browse effect"),
    }
    assert_eq!(app.pending, None);
}

#[test]
fn b_followed_by_other_key_cancels() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('b'));
    assert!(matches!(app.handle_key(char_key('x')), Effect::None));
    assert_eq!(app.pending, None);
}

#[test]
fn slash_opens_filter_and_narrows_list() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('/'));
    assert_eq!(app.input, Input::Filter);
    for ch in "codex".chars() {
        app.handle_key(char_key(ch));
    }
    assert_eq!(app.filter, "codex");
    let filtered = app.filtered();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].session_id, "def");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.input, Input::Normal);
    assert_eq!(app.filter, "codex");
}

#[test]
fn filter_matches_cached_branches_without_filesystem_repo() {
    let mut app = app_with_sessions();
    app.sessions[0].cwd = Some("/nonexistent/repo-a".into());
    app.sessions[1].cwd = Some("/nonexistent/repo-b".into());
    app.branches
        .borrow_mut()
        .insert("/nonexistent/repo-a".into(), Some("feat/alpha".into()));
    app.branches
        .borrow_mut()
        .insert("/nonexistent/repo-b".into(), Some("main".into()));

    app.handle_key(char_key('/'));
    for ch in "ALPHA".chars() {
        app.handle_key(char_key(ch));
    }
    let filtered = app.filtered();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].session_id, "abc");
}

#[test]
fn esc_in_filter_clears_and_exits() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('/'));
    app.handle_key(char_key('x'));
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.input, Input::Normal);
    assert!(app.filter.is_empty());
    assert_eq!(app.filtered().len(), 3);
}

#[test]
fn esc_clears_filter_before_quitting() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('/'));
    app.handle_key(char_key('x'));
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.handle_key(key(KeyCode::Esc)), Effect::None));
    assert!(app.filter.is_empty());
    assert!(matches!(app.handle_key(key(KeyCode::Esc)), Effect::Quit));
}

#[test]
fn q_and_ctrl_c_quit() {
    let mut app = app_with_sessions();
    assert!(matches!(app.handle_key(char_key('q')), Effect::Quit));
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(matches!(app.handle_key(ctrl_c), Effect::Quit));
}

#[test]
fn question_mark_opens_help_and_any_key_closes_it() {
    let mut app = app_with_sessions();
    assert!(matches!(app.handle_key(shift_char_key('?')), Effect::None));
    assert_eq!(app.input, Input::Help);
    assert!(matches!(app.handle_key(char_key('j')), Effect::None));
    assert_eq!(app.input, Input::Normal);
    assert_eq!(app.selected, 0);
    app.handle_key(shift_char_key('?'));
    assert!(matches!(app.handle_key(key(KeyCode::Esc)), Effect::None));
    assert_eq!(app.input, Input::Normal);
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(matches!(app.handle_key(ctrl_c), Effect::Quit));
}

fn screen_text(app: &App, width: u16, height: u16) -> String {
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| render(frame, app)).unwrap();
    terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

#[test]
fn footer_keeps_one_short_hint_and_help_sheet_holds_the_rest() {
    let mut app = app_with_sessions();
    let footer = screen_text(&app, 100, 30);
    assert!(!footer.contains("lazygit"), "{footer}");
    assert!(!footer.contains("resume"), "{footer}");
    app.input = Input::Help;
    let help = screen_text(&app, 100, 30);
    assert!(help.contains("Keyboard shortcuts"), "{help}");
    for hint in [
        "active / resumable sessions",
        "attach or focus",
        "resume in tmux",
        "open lazygit",
        "open repo / pr in browser",
        "toggle this help",
        "quit",
    ] {
        assert!(help.contains(hint), "missing {hint:?} in {help}");
    }
}

#[test]
fn question_mark_is_literal_while_filtering() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('/'));
    assert!(matches!(app.handle_key(shift_char_key('?')), Effect::None));
    assert_eq!(app.input, Input::Filter);
    assert_eq!(app.filter, "?");
}

#[test]
fn help_sheet_overlays_a_maximized_preview() {
    let mut app = app_with_sessions();
    app.pane_shows_session = true;
    app.select_preview(Some(preview_pane("%1")));
    app.preview = Some("pane output".into());
    app.handle_key(char_key('='));
    assert!(app.preview_maximized);
    let maximized = screen_text(&app, 100, 30);
    assert!(maximized.contains("pane output"), "{maximized}");
    assert!(!maximized.contains("Keyboard shortcuts"), "{maximized}");
    app.handle_key(shift_char_key('?'));
    let help = screen_text(&app, 100, 30);
    assert!(help.contains("Keyboard shortcuts"), "{help}");
    assert!(help.contains("open lazygit"), "{help}");
    assert_eq!(app.input, Input::Help);
    assert!(app.preview_maximized);
}

#[test]
fn help_sheet_does_not_panic_on_small_terminals() {
    let mut app = app_with_sessions();
    app.input = Input::Help;
    for (width, height) in [(80, 20), (20, 5), (1, 1)] {
        screen_text(&app, width, height);
    }
}

#[test]
fn idle_toggle_requires_resumable_view() {
    let mut app = app_with_sessions();
    app.handle_key(shift_char_key('I'));
    assert_eq!(app.input, Input::Normal);
    assert!(!app.idle_enabled);
    assert!(app.message.is_some());
}

#[test]
fn idle_toggle_prefills_current_duration() {
    let mut app = app_with_sessions();
    app.set_view(View::Resumable);
    app.handle_key(shift_char_key('I'));
    assert_eq!(app.input, Input::Idle);
    assert_eq!(app.idle_input, "20m");
}

#[test]
fn idle_enter_applies_and_marks_dirty() {
    let mut app = app_with_sessions();
    app.set_view(View::Resumable);
    app.handle_key(shift_char_key('I'));
    app.idle_input = "1h".into();
    app.handle_key(key(KeyCode::Enter));
    assert!(app.idle_enabled);
    assert_eq!(app.idle, Duration::from_secs(3600));
    assert_eq!(app.input, Input::Normal);
    assert!(app.dirty);
}

#[test]
fn idle_enter_rejects_invalid_duration() {
    let mut app = app_with_sessions();
    app.set_view(View::Resumable);
    app.handle_key(shift_char_key('I'));
    app.idle_input = "bogus".into();
    app.handle_key(key(KeyCode::Enter));
    assert!(!app.idle_enabled);
    assert_eq!(app.input, Input::Idle);
    assert!(app.message.is_some());
}

#[test]
fn idle_esc_cancels_without_enabling() {
    let mut app = app_with_sessions();
    app.set_view(View::Resumable);
    app.handle_key(shift_char_key('I'));
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.input, Input::Normal);
    assert!(!app.idle_enabled);
}

#[test]
fn idle_toggle_off_when_enabled() {
    let mut app = app_with_sessions();
    app.set_view(View::Resumable);
    app.idle_enabled = true;
    app.handle_key(shift_char_key('I'));
    assert!(!app.idle_enabled);
    assert!(app.dirty);
    assert_eq!(app.input, Input::Normal);
}

#[test]
fn equals_requires_a_preview() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('='));
    assert!(!app.preview_maximized);
    assert!(app.message.is_some());
}

#[test]
fn attach_without_pane_fails_to_focus() {
    let mut app = app_with_sessions();
    let Effect::Focus { session, hub } = app.handle_key(char_key('a')) else {
        panic!("expected a focus effect");
    };
    let error = providers::focus(&app.ctx, hub.as_ref(), &session).unwrap_err();
    assert_eq!(error.to_string(), "selected session is not in a tmux pane");
}

#[test]
fn attach_focuses_selected_desktop_session() {
    let mut app = desktop_app();
    app.selected_pane = Some(preview_pane("%1"));
    // A desktop session never reaches the pane, so its provider focuses the
    // desktop app instead.
    let effect = app.handle_key(char_key('a'));
    let (session, target) = focus_target(&app, effect);
    assert_eq!(
        (session.provider.as_str(), session.session_id.as_str()),
        ("claude", "one")
    );
    assert_eq!(target, Target::Unhosted);
    app.selected = 1;
    app.update_selection();
    app.selected_pane = Some(preview_pane("%2"));
    let effect = app.handle_key(char_key('a'));
    let (session, target) = focus_target(&app, effect);
    assert_eq!(
        (session.provider.as_str(), session.session_id.as_str()),
        ("codex", "two")
    );
    assert_eq!(target, Target::Unhosted);
}

#[test]
fn attach_keeps_tmux_for_cli_sessions() {
    for provider in ["claude", "codex"] {
        let mut app = app_with_sessions();
        app.sessions[0].provider = provider.into();
        app.selected_pane = Some(preview_pane("%1"));
        let effect = app.handle_key(char_key('a'));
        assert_eq!(focus_target(&app, effect).1, Target::Tmux);
    }
}

#[test]
fn desktop_focus_error_is_displayed() {
    let mut app = desktop_app();
    app.needs_redraw = false;
    app.handle_fetched(Fetched::Focus(Err(anyhow::anyhow!(
        "no matching active Claude Desktop session found"
    ))));
    assert_eq!(
        app.message.as_deref(),
        Some("focus: no matching active Claude Desktop session found")
    );
    assert!(app.needs_redraw);
}

#[test]
fn resume_requires_resumable_view() {
    let mut app = app_with_sessions();
    assert!(matches!(app.handle_key(char_key('r')), Effect::None));
    assert!(app.message.is_some());
}

#[test]
fn resume_returns_selected_session() {
    let mut app = app_with_sessions();
    app.set_view(View::Resumable);
    app.handle_key(char_key('j'));
    match app.handle_key(char_key('r')) {
        Effect::Resume(session) => assert_eq!(session.session_id, "def"),
        _ => panic!("expected resume effect"),
    }
}

#[test]
fn d_starts_confirmation_without_removing() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('j'));
    assert!(matches!(app.handle_key(char_key('d')), Effect::None));
    assert_eq!(app.input, Input::Confirm);
    assert_eq!(app.confirm_session.as_ref().unwrap().session_id, "def");
}

#[test]
fn confirm_yes_removes_the_prompted_session() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('j'));
    app.handle_key(char_key('d'));
    match app.handle_key(char_key('y')) {
        Effect::Remove(session) => assert_eq!(session.session_id, "def"),
        _ => panic!("expected remove effect"),
    }
    assert_eq!(app.input, Input::Normal);
    assert!(app.confirm_session.is_none());
}

#[test]
fn confirmation_target_is_fixed_at_prompt() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('j'));
    app.handle_key(char_key('d'));
    app.sessions.reverse();
    match app.handle_key(char_key('y')) {
        Effect::Remove(session) => assert_eq!(session.session_id, "def"),
        _ => panic!("expected remove effect"),
    }
}

#[test]
fn confirm_cancel_keys_keep_the_session() {
    for cancel in [KeyCode::Esc, KeyCode::Char('n'), KeyCode::Char('N')] {
        let mut app = app_with_sessions();
        app.handle_key(char_key('d'));
        assert!(matches!(app.handle_key(key(cancel)), Effect::None));
        assert_eq!(app.input, Input::Normal);
        assert!(app.confirm_session.is_none());
    }
}

#[test]
fn m_opens_memo_input_prefilled_and_enter_emits_effect() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('j'));
    assert!(matches!(app.handle_key(char_key('m')), Effect::None));
    assert_eq!(app.input, Input::Memo);
    assert_eq!(app.memo_input, "");
    assert_eq!(app.memo_session.as_ref().unwrap().session_id, "def");
    for ch in "investigate flaky CI".chars() {
        app.handle_key(char_key(ch));
    }
    match app.handle_key(key(KeyCode::Enter)) {
        Effect::Memo(session, memo) => {
            assert_eq!(session.session_id, "def");
            assert_eq!(memo, "investigate flaky CI");
        }
        _ => panic!("expected memo effect"),
    }
    assert_eq!(app.input, Input::Normal);
    assert!(app.memo_session.is_none());

    app.sessions[0].memo = Some("old memo".into());
    app.handle_key(char_key('k'));
    app.handle_key(char_key('m'));
    assert_eq!(app.memo_input, "old memo");
    app.handle_key(key(KeyCode::Backspace));
    assert_eq!(app.memo_input, "old mem");
    match app.handle_key(key(KeyCode::Enter)) {
        Effect::Memo(session, memo) => {
            assert_eq!(session.session_id, "abc");
            assert_eq!(memo, "old mem");
        }
        _ => panic!("expected memo effect"),
    }
}

#[test]
fn shift_m_opens_message_input_and_enter_emits_effect() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('j'));
    assert!(matches!(app.handle_key(shift_char_key('M')), Effect::None));
    assert_eq!(app.input, Input::Message);
    assert!(app.message_input.is_empty());
    assert_eq!(app.message_session.as_ref().unwrap().session_id, "def");
    for ch in "please rebase".chars() {
        app.handle_key(char_key(ch));
    }
    match app.handle_key(key(KeyCode::Enter)) {
        Effect::Send(session, message) => {
            assert_eq!(session.session_id, "def");
            assert_eq!(message, "please rebase");
        }
        _ => panic!("expected send effect"),
    }
    assert_eq!(app.input, Input::Normal);
    assert!(app.message_session.is_none());
}

#[test]
fn message_esc_cancels_without_effect() {
    let mut app = app_with_sessions();
    app.handle_key(shift_char_key('M'));
    app.handle_key(char_key('x'));
    assert!(matches!(app.handle_key(key(KeyCode::Esc)), Effect::None));
    assert_eq!(app.input, Input::Normal);
    assert!(app.message_session.is_none());
    assert!(app.message_input.is_empty());
}

#[test]
fn empty_message_is_not_sent() {
    let mut app = app_with_sessions();
    app.handle_key(shift_char_key('M'));
    assert!(matches!(app.handle_key(key(KeyCode::Enter)), Effect::None));
    assert_eq!(app.input, Input::Message);
    assert_eq!(app.message.as_deref(), Some("message is empty"));
}

#[test]
fn shift_m_on_waiting_session_warns_without_composing() {
    let mut app = app_with_sessions();
    app.sessions[0].status = AgentStatus::Waiting;
    assert!(matches!(app.handle_key(shift_char_key('M')), Effect::None));
    assert_eq!(app.input, Input::Normal);
    assert!(app.message_session.is_none());
    assert!(
        app.message
            .as_deref()
            .is_some_and(|message| message.contains("waiting on a permission prompt"))
    );
}

#[test]
fn shift_m_requires_active_view_and_a_selected_session() {
    let mut app = app_with_sessions();
    app.set_view(View::Resumable);
    app.dirty = false;
    assert!(matches!(app.handle_key(shift_char_key('M')), Effect::None));
    assert_eq!(app.input, Input::Normal);
    assert!(app.message.is_some());

    let mut app = App::new(&test_ctx());
    assert!(matches!(app.handle_key(shift_char_key('M')), Effect::None));
    assert_eq!(app.input, Input::Normal);
    assert!(app.message.is_some());
}

#[test]
fn memo_esc_cancels_without_effect() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('m'));
    app.handle_key(char_key('x'));
    assert!(matches!(app.handle_key(key(KeyCode::Esc)), Effect::None));
    assert_eq!(app.input, Input::Normal);
    assert!(app.memo_session.is_none());
    assert!(app.memo_input.is_empty());
}

#[test]
fn m_without_sessions_shows_message() {
    let mut app = App::new(&test_ctx());
    assert!(matches!(app.handle_key(char_key('m')), Effect::None));
    assert_eq!(app.input, Input::Normal);
    assert!(app.message.is_some());
}

#[test]
fn list_shows_memo_instead_of_title() {
    let mut app = app_with_sessions();
    app.sessions[0].memo = Some("my note".into());
    let buffer = list_buffer(&app, 12);
    let text = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(text.contains("my note"), "{text}");
    assert!(!text.contains("Fix attach"), "{text}");
}

#[test]
fn d_without_sessions_shows_message() {
    let mut app = App::new(&test_ctx());
    assert!(matches!(app.handle_key(char_key('d')), Effect::None));
    assert_eq!(app.input, Input::Normal);
    assert!(app.message.is_some());
}

#[test]
fn w_sets_grouping_independently_of_sort_without_changing_selection() {
    let mut app = app_with_sessions();
    app.selected = 1;
    assert_eq!(app.group, None);
    app.needs_redraw = false;
    assert!(matches!(app.handle_key(char_key('w')), Effect::None));
    assert_eq!(app.pending, Some(Pending::W));
    assert!(matches!(app.handle_key(char_key('s')), Effect::None));
    assert_eq!(app.pending, None);
    assert_eq!(app.group, Some(Sort::Status));
    assert_eq!(app.sort, Sort::Created);
    assert!(app.needs_redraw);
    assert_eq!(app.selected_session().unwrap().session_id, "def");
    app.handle_key(char_key('s'));
    app.handle_key(char_key('a'));
    assert_eq!(app.sort, Sort::Provider);
    assert_eq!(app.group, Some(Sort::Status));
    app.handle_key(char_key('j'));
    assert_eq!(app.selected_session().unwrap().session_id, "ghi");
    app.handle_key(char_key('k'));
    assert_eq!(app.selected_session().unwrap().session_id, "def");
    app.handle_key(char_key('w'));
    app.handle_key(char_key('n'));
    assert_eq!(app.group, None);
    assert_eq!(app.sort, Sort::Provider);
    assert_eq!(app.selected_session().unwrap().session_id, "def");
    app.handle_key(char_key('/'));
    app.handle_key(char_key('w'));
    assert_eq!(app.filter, "w");
    assert_eq!(app.group, None);
}

#[test]
fn time_groups_use_sort_timestamp_and_exact_bucket_boundaries() {
    let now = 1_000_000_000;
    let mut session = listed("claude", "a", None);
    for (age, expected) in [
        (0, "1h"),
        (3_600_000, "1h"),
        (3_600_001, "1d"),
        (86_400_000, "1d"),
        (86_400_001, "7d"),
        (604_800_000, "7d"),
        (604_800_001, ">7d"),
    ] {
        session.created_ms = now - age;
        session.last_report_ms = now;
        assert_eq!(session_group(&session, Sort::Created, now), expected);
        assert_eq!(session_group(&session, Sort::Activity, now), "1h");
        session.last_report_ms = now - age;
        assert_eq!(session_group(&session, Sort::Activity, now), expected);
    }
    session.created_ms = now + 1;
    assert_eq!(session_group(&session, Sort::Created, now), "1h");
}

#[test]
fn directory_headers_indent_worktrees_under_their_repo() {
    let mut app = app_with_sessions();
    app.sessions.clear();
    for (index, cwd) in [
        "/home/me/codebase/acme-platform",
        "/home/me/codebase/acme-platform.worktrees/feature-x",
        "/home/me/codebase/acme-platform/.claude/worktrees/fix-crash",
        "/home/me/codebase/worktrees/acme-platform/review-y",
        "/berth-test/codex/worktrees/ab12/acme-platform",
    ]
    .into_iter()
    .enumerate()
    {
        let mut session = listed("claude", &format!("s{index}"), None);
        session.cwd = Some(cwd.into());
        app.sessions.push(session);
    }
    app.set_sort(Sort::Directory);
    app.set_group(Some(Sort::Directory));
    assert_eq!(
        group_headers(&list_buffer(&app, 14)),
        [
            "acme-platform",
            "  ab12",
            "  feature-x",
            "  fix-crash",
            "  review-y",
        ]
    );
}

#[test]
fn directory_headers_keep_a_repos_worktrees_together() {
    let mut app = app_with_sessions();
    app.sessions.clear();
    app.ctx.home = PathBuf::from("/Users/me");
    for (index, cwd) in [
        "/Users/me/codebase/zeta-repo",
        "/Users/me/codebase/worktrees/acme-platform/review-y",
        "/Users/me/codebase/acme-platform",
        "/Users/me/codebase/acme-platform/.claude/worktrees/fix-crash",
    ]
    .into_iter()
    .enumerate()
    {
        let mut session = listed("claude", &format!("s{index}"), None);
        session.cwd = Some(cwd.into());
        app.sessions.push(session);
    }
    app.set_sort(Sort::Directory);
    app.set_group(Some(Sort::Directory));
    assert_eq!(
        group_headers(&list_buffer(&app, 12)),
        ["acme-platform", "  fix-crash", "  review-y", "zeta-repo"]
    );
}

#[test]
fn directory_headers_show_the_repo_when_no_agent_runs_in_the_main_checkout() {
    let mut app = app_with_sessions();
    app.sessions.clear();
    app.ctx.home = PathBuf::from("/Users/me");
    for (index, cwd) in [
        "/Users/me/codebase/worktrees/acme-platform/review-y",
        "/Users/me/codebase/acme-platform.worktrees/feature-x",
    ]
    .into_iter()
    .enumerate()
    {
        let mut session = listed("claude", &format!("s{index}"), None);
        session.cwd = Some(cwd.into());
        app.sessions.push(session);
    }
    app.set_sort(Sort::Directory);
    app.set_group(Some(Sort::Directory));
    assert_eq!(
        group_headers(&list_buffer(&app, 12)),
        ["acme-platform", "  feature-x", "  review-y"]
    );
}

#[test]
fn directory_headers_do_not_repeat_the_repo_for_its_worktrees() {
    let mut app = app_with_sessions();
    app.sessions.clear();
    app.ctx.home = PathBuf::from("/Users/me");
    for (index, cwd) in [
        "/Users/me/codebase/worktrees/acme-platform/review-y",
        "/Users/me/codebase/worktrees/acme-platform/review-y/src",
        "/Users/me/codebase/acme-platform",
    ]
    .into_iter()
    .enumerate()
    {
        let mut session = listed("claude", &format!("s{index}"), None);
        session.cwd = Some(cwd.into());
        app.sessions.push(session);
    }
    app.set_sort(Sort::Directory);
    app.set_group(Some(Sort::Directory));
    // Both paths of the same checkout share one worktree header.
    assert_eq!(
        group_headers(&list_buffer(&app, 12)),
        ["acme-platform", "  review-y"]
    );
}

#[test]
fn directory_headers_keep_same_named_worktrees_apart() {
    let mut app = app_with_sessions();
    app.sessions.clear();
    for (index, cwd) in [
        "/home/me/a/proj/.worktrees/x",
        "/home/me/b/proj/.worktrees/x",
    ]
    .into_iter()
    .enumerate()
    {
        let mut session = listed("claude", &format!("s{index}"), None);
        session.cwd = Some(cwd.into());
        app.sessions.push(session);
    }
    app.set_sort(Sort::Directory);
    app.set_group(Some(Sort::Directory));
    assert_eq!(
        group_headers(&list_buffer(&app, 12)),
        ["proj", "  x", "  x"]
    );
}

#[test]
fn navigation_crosses_directory_header_boundaries() {
    let mut app = app_with_sessions();
    app.sessions.clear();
    app.ctx.home = PathBuf::from("/Users/me");
    for (index, cwd) in [
        "/Users/me/codebase/acme-platform",
        "/Users/me/codebase/acme-platform/.claude/worktrees/fix-crash",
        "/Users/me/codebase/worktrees/acme-platform/review-y",
        "/Users/me/codebase/worktrees/acme-platform/review-y/src",
    ]
    .into_iter()
    .enumerate()
    {
        let mut session = listed("claude", &format!("s{index}"), None);
        session.cwd = Some(cwd.into());
        app.sessions.push(session);
    }
    app.set_sort(Sort::Directory);
    app.set_group(Some(Sort::Directory));
    assert_eq!(
        group_headers(&list_buffer(&app, 12)),
        ["acme-platform", "  fix-crash", "  review-y"]
    );
    // Headers are not selectable: j steps through the four sessions only.
    for expected in ["s1", "s2", "s3", "s3"] {
        app.handle_key(char_key('j'));
        assert_eq!(app.selected_session().unwrap().session_id, expected);
    }
    for expected in ["s2", "s1", "s0", "s0"] {
        app.handle_key(char_key('k'));
        assert_eq!(app.selected_session().unwrap().session_id, expected);
    }
    // A viewport shorter than the headers above the selection still shows the
    // selected session row.
    for _ in 0..2 {
        app.handle_key(char_key('j'));
    }
    let small = list_buffer(&app, 4);
    assert!((1..3).any(|y| small[(1, y)].bg == latte::SURFACE0));
}

#[test]
fn directory_headers_keep_plain_checkouts_apart_from_same_named_worktrees() {
    let mut app = app_with_sessions();
    app.sessions.clear();
    for (index, cwd) in [
        "/home/me/a/proj",
        "/home/me/b/proj",
        "/home/me/a/proj/.worktrees/x",
        "/home/me/b/proj/.worktrees/x",
    ]
    .into_iter()
    .enumerate()
    {
        let mut session = listed("claude", &format!("s{index}"), None);
        session.cwd = Some(cwd.into());
        app.sessions.push(session);
    }
    app.set_sort(Sort::Directory);
    app.set_group(Some(Sort::Directory));
    // Plain checkouts always open their own header, and worktrees sort by
    // their checkout path, so same-named repos never merge their sessions.
    assert_eq!(
        group_headers(&list_buffer(&app, 12)),
        ["proj", "proj", "  x", "  x"]
    );
}

#[test]
fn directory_headers_truncate_worktrees_before_the_repo() {
    let mut app = app_with_sessions();
    app.sessions.clear();
    app.ctx.home = PathBuf::from("/Users/ian");
    let mut session = listed("claude", "s0", None);
    session.cwd = Some(
        "/Users/ian/.herdr/worktrees/gradual-platform/SC-13512-SC-14616-cs-phase-4-integration"
            .into(),
    );
    app.sessions.push(session);
    app.set_sort(Sort::Directory);
    app.set_group(Some(Sort::Directory));
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 5)).unwrap();
    terminal
        .draw(|frame| render_list(frame, &app, frame.area()))
        .unwrap();
    let headers = group_headers(terminal.backend().buffer());
    assert_eq!(headers[0], "gradual-platform");
    assert_eq!(headers[1].chars().count(), 2 + (40 - 4) - 2);
    assert!(headers[1].starts_with("  SC-13512-"), "{headers:?}");
    assert!(headers[1].ends_with('…'), "{headers:?}");

    // Narrower than the header budget must still render without panicking.
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(6, 5)).unwrap();
    terminal
        .draw(|frame| render_list(frame, &app, frame.area()))
        .unwrap();
    assert_eq!(group_headers(terminal.backend().buffer()), ["g…", "  …"]);
}

fn list_buffer(app: &App, height: u16) -> ratatui::buffer::Buffer {
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, height)).unwrap();
    terminal
        .draw(|frame| render_list(frame, app, frame.area()))
        .unwrap();
    terminal.backend().buffer().clone()
}

fn group_headers(buffer: &ratatui::buffer::Buffer) -> Vec<String> {
    (1..buffer.area.height - 1)
        .filter(|&y| buffer[(1, y)].bg == latte::MANTLE)
        .map(|y| {
            let text: String = (1..buffer.area.width - 1)
                .map(|x| buffer[(x, y)].symbol())
                .collect();
            let text = text.trim_end();
            text.strip_prefix(' ').unwrap_or(text).to_string()
        })
        .collect()
}

#[test]
fn list_groups_follow_group_criterion_and_filter_without_selecting_headers() {
    let mut app = app_with_sessions();
    app.set_group(Some(Sort::Created));
    app.sessions[1].status = AgentStatus::Waiting;
    app.sessions[2].status = AgentStatus::Done;
    let now = crate::store::now_ms();
    for (i, session) in app.sessions.iter_mut().enumerate() {
        session.created_ms = now - [1_000, 7_200_000, 172_800_000][i];
        session.last_report_ms = now - [700_000_000, 172_800_000, 7_200_000][i];
    }
    for (group, expected) in [
        (Sort::Created, vec!["1h", "1d", "7d"]),
        (Sort::Activity, vec!["1d", "7d", ">7d"]),
        (Sort::Provider, vec!["claude", "codex", "pi"]),
        (Sort::Status, vec!["waiting", "running", "done"]),
        (Sort::Directory, vec!["project"]),
    ] {
        app.set_sort(group);
        app.set_group(Some(group));
        assert_eq!(group_headers(&list_buffer(&app, 12)), expected);
        assert_eq!(app.selected_session().unwrap().session_id, "abc");
    }
    app.set_sort(Sort::Provider);
    app.set_group(Some(Sort::Provider));
    app.selected = 1;
    let buffer = list_buffer(&app, 12);
    assert_eq!(buffer[(1, 3)].bg, latte::MANTLE);
    assert_eq!(buffer[(1, 4)].bg, latte::SURFACE0);
    assert_eq!(buffer[(6, 4)].symbol(), "W");
    let small = list_buffer(&app, 4);
    assert!((1..3).any(|y| small[(1, y)].bg == latte::SURFACE0 && small[(6, y)].symbol() == "W"));
    app.filter = "docs".into();
    app.clamp_selection();
    assert_eq!(group_headers(&list_buffer(&app, 12)), ["codex"]);
    app.filter = "no matching sessions".into();
    assert!(group_headers(&list_buffer(&app, 12)).is_empty());
}

#[test]
fn selection_leaves_the_logo_glyph_weight_untouched() {
    let mut app = app_with_sessions();
    app.selected = 1;
    let buffer = list_buffer(&app, 12);
    assert_eq!(buffer[(2, 1)].symbol(), "✻");
    assert_eq!(buffer[(2, 2)].symbol(), "⌘");
    assert!(!buffer[(2, 1)].modifier.contains(Modifier::BOLD));
    assert!(!buffer[(2, 2)].modifier.contains(Modifier::BOLD));
    assert!(!buffer[(4, 1)].modifier.contains(Modifier::BOLD));
    assert!(buffer[(4, 2)].modifier.contains(Modifier::BOLD));
}

#[test]
fn directory_groups_do_not_merge_paths_with_identical_short_labels() {
    let mut app = app_with_sessions();
    app.sessions[0].cwd = Some("/a/codebase/project".into());
    app.sessions[1].cwd = Some("/b/codebase/project".into());
    app.sessions[2].cwd = None;
    app.set_sort(Sort::Directory);
    app.set_group(Some(Sort::Directory));
    assert_eq!(
        group_headers(&list_buffer(&app, 12)),
        ["project", "project", "-"]
    );
    app.handle_key(char_key('w'));
    app.handle_key(char_key('n'));
    assert!(group_headers(&list_buffer(&app, 12)).is_empty());
}

#[test]
fn sort_sessions_orders_newest_first_with_stable_ties() {
    let mut a = listed("claude", "a", None);
    a.created_ms = 100;
    let mut b = listed("codex", "b", None);
    b.created_ms = 300;
    let mut c = listed("pi", "c", None);
    c.created_ms = 200;
    let mut d = listed("claude", "d", None);
    d.created_ms = 200;
    let mut sessions = vec![a, b, c, d];
    sort_sessions(&mut sessions, Sort::Created, None, LabelRoots::default());
    let order: Vec<&str> = sessions.iter().map(|s| s.session_id.as_str()).collect();
    assert_eq!(order, ["b", "d", "c", "a"]);
}

#[test]
fn grouping_orders_by_group_before_sort_without_repeating_headers() {
    let mut app = App::new(&test_ctx());
    for (provider, id, created) in [
        ("pi", "a", 400),
        ("claude", "b", 300),
        ("pi", "c", 200),
        ("claude", "d", 100),
    ] {
        let mut session = listed(provider, id, None);
        session.created_ms = created;
        app.sessions.push(session);
    }
    app.set_sort(Sort::Created);
    app.handle_key(char_key('w'));
    app.handle_key(char_key('a'));
    assert_eq!(app.group, Some(Sort::Provider));
    let order: Vec<&str> = app
        .filtered()
        .iter()
        .map(|s| s.session_id.as_str())
        .collect();
    assert_eq!(order, ["b", "d", "a", "c"]);
    assert_eq!(group_headers(&list_buffer(&app, 12)), ["claude", "pi"]);
}

#[test]
fn sort_keys_reorder_sessions_and_preserve_selection() {
    for (key, sort, expected) in [
        ('t', Sort::Created, ["b", "d", "c", "a"]),
        ('r', Sort::Activity, ["c", "b", "d", "a"]),
        ('a', Sort::Provider, ["d", "a", "b", "c"]),
        ('s', Sort::Status, ["a", "c", "b", "d"]),
        ('d', Sort::Directory, ["d", "c", "a", "b"]),
    ] {
        let mut app = App::new(&test_ctx());
        for (provider, id, created, activity, status, cwd) in [
            ("claude", "a", 100, 100, AgentStatus::Waiting, Some("/z")),
            ("codex", "b", 300, 200, AgentStatus::Done, None),
            ("pi", "c", 200, 300, AgentStatus::Running, Some("/a")),
            ("claude", "d", 200, 100, AgentStatus::Idle, Some("/a")),
        ] {
            let mut session = listed(provider, id, None);
            session.created_ms = created;
            session.last_report_ms = activity;
            session.status = status;
            session.cwd = cwd.map(str::to_string);
            app.sessions.push(session);
        }
        app.selected = 2;
        app.handle_key(char_key('s'));
        assert_eq!(app.pending, Some(Pending::S));
        assert!(matches!(app.handle_key(char_key(key)), Effect::None));
        assert_eq!(app.pending, None);
        assert_eq!(app.input, Input::Normal);
        assert_eq!(app.sort, sort);
        let order: Vec<&str> = app.sessions.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(order, expected, "sort key: s{key}");
        assert_eq!(app.selected_session().unwrap().session_id, "c");
    }
}

#[test]
fn sort_prefix_can_be_cancelled_and_filter_input_stays_literal() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('s'));
    assert!(matches!(app.handle_key(key(KeyCode::Esc)), Effect::None));
    assert_eq!(app.pending, None);
    assert_eq!(app.sort, Sort::Created);
    app.handle_key(char_key('/'));
    app.handle_key(char_key('s'));
    app.handle_key(char_key('r'));
    assert_eq!(app.filter, "sr");
    assert_eq!(app.sort, Sort::Created);
}

#[test]
fn refresh_uses_current_sort_after_mode_change_and_preserves_filtered_selection() {
    let mut app = app_with_sessions();
    for session in &mut app.sessions {
        session.cwd = None;
    }
    app.filter = "docs".into();
    app.refresh_generation = 1;
    let mut sessions = app.sessions.clone();
    sessions[2].last_report_ms = 300;
    sessions[1].last_report_ms = 200;
    app.handle_key(char_key('s'));
    app.handle_key(char_key('r'));
    app.set_view(View::Resumable);
    app.handle_fetched(Fetched::Refresh {
        generation: 1,
        result: Ok(refreshed(sessions)),
    });
    assert_eq!(app.sort, Sort::Activity);
    assert_eq!(app.sessions[0].session_id, "ghi");
    assert_eq!(app.selected_session().unwrap().session_id, "def");
    app.handle_key(key(KeyCode::Esc));
    app.handle_key(char_key('s'));
    app.handle_key(char_key('t'));
    assert_eq!(app.sort, Sort::Created);
    assert_eq!(app.sessions[0].session_id, "abc");
}

#[test]
fn restore_selection_follows_session_across_reorder() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('j'));
    app.handle_key(char_key('j'));
    assert_eq!(app.selected, 2);
    let keep = app
        .selected_session()
        .map(|s| (s.provider.clone(), s.session_id.clone()));
    app.sessions.reverse();
    app.restore_selection(keep);
    assert_eq!(app.selected, 0);
    assert_eq!(app.selected_session().unwrap().session_id, "ghi");
}

#[test]
fn restore_selection_clamps_when_session_is_gone() {
    let mut app = app_with_sessions();
    app.handle_key(char_key('j'));
    app.handle_key(char_key('j'));
    let keep = app
        .selected_session()
        .map(|s| (s.provider.clone(), s.session_id.clone()));
    app.sessions.pop();
    app.restore_selection(keep);
    assert_eq!(app.selected, 1);
    assert_eq!(app.selected_session().unwrap().session_id, "def");
}

#[test]
fn fetched_results_are_cached_and_applied() {
    let mut app = App::new(&test_ctx());
    app.git_cwd = Some("/tmp/project".into());
    app.git_generation = 1;
    app.handle_fetched(Fetched::Git {
        generation: 1,
        cwd: "/tmp/project".into(),
        branch: Some("main".into()),
        info: None,
    });
    assert_eq!(app.branch.as_deref(), Some("main"));
    assert_eq!(
        app.gits
            .get("/tmp/project")
            .and_then(|cached| cached.branch.as_deref()),
        Some("main")
    );
}

#[test]
fn fetched_refresh_preserves_selection_after_navigation_and_reorder() {
    let mut app = app_with_sessions();
    for session in &mut app.sessions {
        session.cwd = None;
    }
    app.refresh_generation = 1;
    let mut sessions = app.sessions.clone();
    sessions[2].created_ms = 100;
    sessions.reverse();
    app.handle_key(char_key('j'));
    app.handle_key(char_key('j'));
    app.handle_fetched(Fetched::Refresh {
        generation: 1,
        result: Ok(refreshed(sessions)),
    });
    assert_eq!(app.selected, 0);
    assert_eq!(app.selected_session().unwrap().session_id, "ghi");
}

#[test]
fn stale_fetches_are_cached_but_not_applied() {
    let mut app = App::new(&test_ctx());
    app.git_cwd = Some("/tmp/project".into());
    app.git_generation = 2;
    app.handle_fetched(Fetched::Git {
        generation: 1,
        cwd: "/tmp/project".into(),
        branch: Some("main".into()),
        info: None,
    });
    assert_eq!(app.branch, None);
    assert!(app.gits.contains_key("/tmp/project"));
}

#[test]
fn reselecting_restores_cached_git_details() {
    let mut app = app_with_sessions();
    app.sessions[1].cwd = Some("/tmp/other".into());
    for (cwd, branch) in [("/tmp/project", "main"), ("/tmp/other", "dev")] {
        app.gits.insert(
            cwd.into(),
            CachedGit {
                branch: Some(branch.into()),
                info: None,
            },
        );
    }
    app.handle_key(char_key('j'));
    assert_eq!(app.branch.as_deref(), Some("dev"));
    app.handle_key(char_key('k'));
    assert_eq!(app.branch.as_deref(), Some("main"));
}

fn preview_pane(id: &str) -> Pane {
    Pane {
        id: id.into(),
        pid: 1,
        session: "test".into(),
        window: "0".into(),
        window_name: "agent".into(),
        path: "/tmp/project".into(),
        host: Host::Tmux,
    }
}

fn start_preview(app: &mut App) -> (String, u64) {
    let now = app.preview_pending_since.unwrap() + PREVIEW_DEBOUNCE;
    match app.next_preview_fetch(now) {
        Some(Fetch::Preview {
            pane_id,
            generation,
        }) => (pane_id, generation),
        _ => panic!("expected preview fetch"),
    }
}

fn finish_preview(app: &mut App, request: (String, u64), content: Option<&str>) {
    app.handle_fetched(Fetched::Preview {
        pane_id: request.0,
        generation: request.1,
        content: content.map(str::to_string),
    });
}

#[test]
fn background_tab_shows_no_pane_preview() {
    let mut app = App::new(&test_ctx());
    app.pane_shows_session = false;
    let mut front = listed("opencode", "ses_front", Some("Front work"));
    front.pane_pid = Some(7);
    front.front = true;
    let mut background = listed("opencode", "ses_bg", Some("Background work"));
    background.pane_pid = Some(7);
    app.sessions = vec![front, background];
    app.selected = 1;

    // The pane screen belongs to the front tab: no panel, no fetch, no
    // cached content, and a late completion cannot leak into the preview.
    app.previews
        .insert("%1".into(), "front session content".into());
    app.select_preview(Some(preview_pane("%1")));
    assert_eq!(
        app.selected_pane.as_ref().map(|pane| pane.id.as_str()),
        Some("%1")
    );
    assert!(!app.has_preview());
    assert!(app.preview.is_none());
    assert!(
        app.next_preview_fetch(app.preview_pending_since.unwrap() + PREVIEW_DEBOUNCE)
            .is_none()
    );
    app.handle_fetched(Fetched::Preview {
        generation: app.preview_generation + 1,
        pane_id: "%1".into(),
        content: Some("front session content".into()),
    });
    assert!(app.preview.is_none());

    // The front session of the same pane previews normally.
    app.pane_shows_session = true;
    app.select_preview(Some(preview_pane("%1")));
    assert!(app.has_preview());
    assert_eq!(app.preview.as_deref(), Some("front session content"));
}

#[test]
fn preview_navigation_is_debounced_to_latest_selection() {
    let mut app = App::new(&test_ctx());
    app.select_preview(Some(preview_pane("%1")));
    let since = app.preview_pending_since.unwrap();
    assert!(app.next_preview_fetch(since).is_none());
    app.select_preview(Some(preview_pane("%2")));
    let since = app.preview_pending_since.unwrap();
    assert!(
        app.next_preview_fetch(since + PREVIEW_DEBOUNCE - Duration::from_millis(1))
            .is_none()
    );
    assert_eq!(start_preview(&mut app).0, "%2");
    assert!(app.preview_pending_since.is_none());
}

#[test]
fn preview_serializes_fetches_and_preserves_latest_pending_selection() {
    let mut app = App::new(&test_ctx());
    app.select_preview(Some(preview_pane("%1")));
    let first = start_preview(&mut app);
    app.select_preview(Some(preview_pane("%2")));
    app.select_preview(Some(preview_pane("%3")));
    let since = app.preview_pending_since.unwrap();
    assert!(app.next_preview_fetch(since + REFRESH).is_none());
    assert_eq!(app.preview_pending_since, Some(since));
    app.needs_redraw = false;
    finish_preview(&mut app, first, Some("first pane"));
    assert!(!app.needs_redraw);
    assert!(app.preview.is_none());
    assert_eq!(
        app.previews.get("%1").map(String::as_str),
        Some("first pane")
    );
    assert_eq!(start_preview(&mut app).0, "%3");
}

#[test]
fn preview_reselection_keeps_cache_until_changed_content_arrives() {
    let mut app = App::new(&test_ctx());
    app.select_preview(Some(preview_pane("%1")));
    let first = start_preview(&mut app);
    finish_preview(&mut app, first, Some("cached"));
    app.select_preview(Some(preview_pane("%2")));
    app.select_preview(Some(preview_pane("%1")));
    assert_eq!(app.preview.as_deref(), Some("cached"));
    let second = start_preview(&mut app);
    assert_eq!(app.preview.as_deref(), Some("cached"));
    app.needs_redraw = false;
    finish_preview(&mut app, second, Some("cached"));
    assert!(!app.needs_redraw);
    app.preview_pending_since = Some(Instant::now());
    let third = start_preview(&mut app);
    finish_preview(&mut app, third, Some("updated"));
    assert!(app.needs_redraw);
    assert_eq!(app.preview.as_deref(), Some("updated"));
}

#[test]
fn failed_preview_preserves_cache_and_allows_retry() {
    let mut app = App::new(&test_ctx());
    app.previews.insert("%1".into(), "cached".into());
    app.select_preview(Some(preview_pane("%1")));
    let request = start_preview(&mut app);
    app.needs_redraw = false;
    finish_preview(&mut app, request, None);
    assert!(app.preview_in_flight.is_none());
    assert_eq!(app.preview.as_deref(), Some("cached"));
    assert!(!app.needs_redraw);
    app.preview_pending_since = Some(Instant::now());
    assert_eq!(start_preview(&mut app).0, "%1");
}

#[test]
fn outdated_preview_completion_cannot_release_current_fetch() {
    let mut app = App::new(&test_ctx());
    app.select_preview(Some(preview_pane("%1")));
    let first = start_preview(&mut app);
    finish_preview(&mut app, first.clone(), Some("first"));
    app.preview_pending_since = Some(Instant::now());
    let second = start_preview(&mut app);
    app.needs_redraw = false;
    finish_preview(&mut app, first, Some("outdated"));
    assert_eq!(app.preview_in_flight, Some(second.1));
    assert_eq!(app.preview.as_deref(), Some("first"));
    assert!(!app.needs_redraw);
}

#[test]
fn deselecting_preview_clears_pending_work_and_ignores_completion() {
    let mut app = App::new(&test_ctx());
    app.select_preview(Some(preview_pane("%1")));
    let request = start_preview(&mut app);
    app.select_preview(None);
    app.needs_redraw = false;
    finish_preview(&mut app, request, Some("old pane"));
    assert!(app.preview.is_none());
    assert!(app.preview_pending_since.is_none());
    assert!(app.preview_in_flight.is_none());
    assert!(!app.needs_redraw);
    assert!(app.next_preview_fetch(Instant::now() + REFRESH).is_none());
}

fn desktop_app() -> App {
    let mut app = App::new(&test_ctx());
    app.sessions = vec![listed("claude", "one", None), listed("codex", "two", None)];
    for session in &mut app.sessions {
        session.source = Source::Desktop;
        session.transcript_path = Some(format!("/logs/{}.jsonl", session.session_id));
    }
    app.update_selection();
    app
}

fn transcript_completion(app: &mut App, content: &str) -> Fetched {
    let now = app.preview_pending_since.unwrap() + PREVIEW_DEBOUNCE;
    let Some(Fetch::Transcript {
        source,
        reader,
        details,
        generation,
    }) = app.next_preview_fetch(now)
    else {
        panic!("expected transcript fetch");
    };
    Fetched::Transcript {
        source,
        reader,
        details,
        generation,
        content: content.into(),
    }
}

#[test]
fn t_toggles_conversation_details_and_requests_a_new_preview() {
    let mut app = desktop_app();
    let first = transcript_completion(&mut app, "Assistant: hi");
    app.handle_fetched(first);
    assert!(!app.show_details);
    assert_eq!(app.preview.as_deref(), Some("Assistant: hi"));

    app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
    assert!(app.show_details);
    assert!(app.preview_pending_since.is_some());
    assert!(app.preview.is_none());
    let detailed = transcript_completion(&mut app, "Tool: Read\n\nAssistant: hi");
    assert!(matches!(
        detailed,
        Fetched::Transcript { details: true, .. }
    ));
    app.handle_fetched(detailed);
    assert_eq!(app.preview.as_deref(), Some("Tool: Read\n\nAssistant: hi"));

    app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
    assert!(!app.show_details);
    let concise = transcript_completion(&mut app, "Assistant: hi");
    assert!(matches!(
        concise,
        Fetched::Transcript { details: false, .. }
    ));
    app.handle_fetched(concise);
    assert_eq!(app.preview.as_deref(), Some("Assistant: hi"));
}

#[test]
fn desktop_reselection_shows_cached_preview_while_refreshing() {
    let mut app = desktop_app();
    let first = transcript_completion(&mut app, "first session");
    app.handle_fetched(first);
    app.selected = 1;
    app.update_selection();
    assert!(app.preview.is_none());
    let second = transcript_completion(&mut app, "second session");
    app.handle_fetched(second);

    app.selected = 0;
    app.update_selection();
    assert_eq!(app.preview.as_deref(), Some("first session"));
    let refresh = transcript_completion(&mut app, "updated first session");
    assert_eq!(app.preview.as_deref(), Some("first session"));
    app.handle_fetched(refresh);
    assert_eq!(app.preview.as_deref(), Some("updated first session"));

    // Reusing a session ID with a different transcript must not reuse its text.
    app.sessions[0].transcript_path = Some("/logs/replacement.jsonl".into());
    app.update_selection();
    assert!(app.preview.is_none());
}

#[test]
fn background_transcript_results_warm_cache_without_overwriting_newer_results() {
    let mut app = desktop_app();
    let first = transcript_completion(&mut app, "first session");
    let Fetched::Transcript {
        source,
        details,
        generation,
        ..
    } = &first
    else {
        unreachable!()
    };
    let outdated = Fetched::Transcript {
        source: source.clone(),
        reader: Box::default(),
        content: "outdated first session".into(),
        details: *details,
        generation: *generation,
    };
    app.selected = 1;
    app.update_selection();
    let second = transcript_completion(&mut app, "second session");
    let in_flight = app.preview_in_flight;
    app.handle_fetched(first);
    assert!(app.preview.is_none());
    assert_eq!(app.preview_in_flight, in_flight);
    app.handle_fetched(second);

    app.selected = 0;
    app.update_selection();
    assert_eq!(app.preview.as_deref(), Some("first session"));
    let refresh = transcript_completion(&mut app, "new first session");
    app.handle_fetched(refresh);
    app.handle_fetched(outdated);
    app.selected = 1;
    app.update_selection();
    assert_eq!(app.preview.as_deref(), Some("second session"));
    app.selected = 0;
    app.update_selection();
    assert_eq!(app.preview.as_deref(), Some("new first session"));
}

#[test]
fn desktop_navigation_rejects_old_results_even_after_reselection() {
    let mut app = desktop_app();
    let first = transcript_completion(&mut app, "old first session");
    app.selected = 1;
    app.update_selection();
    let second = transcript_completion(&mut app, "second session");
    app.selected = 0;
    app.update_selection();
    let newest = transcript_completion(&mut app, "new first session");
    let in_flight = app.preview_in_flight;
    app.handle_fetched(first);
    app.handle_fetched(second);
    assert!(app.preview.is_none());
    assert_eq!(app.preview_in_flight, in_flight);
    app.handle_fetched(newest);
    assert_eq!(app.preview.as_deref(), Some("new first session"));
    assert!(app.preview_in_flight.is_none());
}

#[test]
fn desktop_preview_refreshes_and_supports_zoom_and_focus() {
    let mut app = desktop_app();
    let result = transcript_completion(&mut app, "Assistant: ready");
    app.handle_fetched(result);
    assert!(app.has_preview());
    app.toggle_maximized();
    assert!(app.preview_maximized);
    let effect = app.attach_selected();
    assert_eq!(focus_target(&app, effect).1, Target::Unhosted);
    app.apply_refresh(refreshed(app.sessions.clone()));
    let result = transcript_completion(&mut app, "Assistant: updated");
    app.handle_fetched(result);
    assert_eq!(app.preview.as_deref(), Some("Assistant: updated"));
    app.sessions[0].transcript_path = Some("/logs/replaced.jsonl".into());
    app.update_selection();
    assert!(app.preview.is_none());
    assert!(app.preview_pending_since.is_some());
    app.sessions.clear();
    app.update_selection();
    assert!(!app.has_preview());
    assert!(app.preview.is_none());
}

#[test]
fn desktop_preview_wraps_and_follows_the_last_visible_line() {
    let mut app = desktop_app();
    let result = transcript_completion(
        &mut app,
        "Assistant: this long response wraps across several lines\nLAST",
    );
    app.handle_fetched(result);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(20, 5)).unwrap();
    terminal
        .draw(|frame| render_preview(frame, &app, frame.area()))
        .unwrap();
    let buffer = terminal.backend().buffer();
    assert_eq!(buffer[(1, 3)].symbol(), "L");
    assert_eq!(buffer[(4, 3)].symbol(), "T");
}

#[test]
fn desktop_without_path_shows_unavailable_state_and_accepts_later_hook() {
    let mut app = desktop_app();
    app.sessions[0].transcript_path = None;
    app.update_selection();
    let now = app.preview_pending_since.unwrap() + PREVIEW_DEBOUNCE;
    let Some(Fetch::Transcript {
        source,
        mut reader,
        details,
        generation,
    }) = app.next_preview_fetch(now)
    else {
        panic!("expected transcript fetch");
    };
    let content = reader.preview(&source, crate::transcript::Style::conversation(details));
    app.handle_fetched(Fetched::Transcript {
        source,
        reader,
        details,
        generation,
        content,
    });
    assert!(
        app.preview
            .as_deref()
            .unwrap()
            .contains("Transcript unavailable")
    );
    app.sessions[0].transcript_path = Some("/logs/arrived.jsonl".into());
    app.update_selection();
    assert!(app.preview.is_none());
    assert!(app.preview_pending_since.is_some());
}

fn cli_app(provider: &str) -> App {
    let mut app = App::new(&test_ctx());
    let mut session = listed(provider, "one", None);
    session.transcript_path = Some("/logs/one.jsonl".into());
    app.sessions = vec![session];
    app.update_selection();
    app
}

#[test]
fn cli_without_front_pane_previews_conversation_when_supported() {
    for provider in ["agy", "claude", "codebuddy", "codex", "omp", "pi"] {
        let mut app = cli_app(provider);
        assert!(app.selected_transcript.is_some(), "{provider}");
        assert!(app.has_preview(), "{provider}");
        let result = transcript_completion(&mut app, "Assistant: hi");
        app.handle_fetched(result);
        assert_eq!(app.preview.as_deref(), Some("Assistant: hi"), "{provider}");
    }
}

#[test]
fn cli_without_front_pane_needs_provider_transcript_support() {
    let mut app = cli_app("opencode");
    assert!(app.selected_transcript.is_none());
    assert!(!app.has_preview());
    assert!(app.preview.is_none());
    assert!(app.next_preview_fetch(Instant::now() + REFRESH).is_none());
}

#[test]
fn background_tab_cli_session_previews_conversation_over_pane_screen() {
    let mut app = cli_app("claude");
    // The session is also hosted as a background tab of a pane: the pane stays
    // known for attach, but the conversation provides the preview content.
    app.select_preview(Some(preview_pane("%1")));
    assert!(!app.pane_shows_session);
    let result = transcript_completion(&mut app, "Assistant: hi");
    app.handle_fetched(result);
    assert_eq!(app.preview.as_deref(), Some("Assistant: hi"));
    let effect = app.attach_selected();
    assert_eq!(focus_target(&app, effect).1, Target::Tmux);

    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 5)).unwrap();
    terminal
        .draw(|frame| render_preview(frame, &app, frame.area()))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let title: String = (0..60).map(|x| buffer[(x, 0)].symbol()).collect();
    assert!(title.contains("Conversation"), "{title}");
}

#[test]
fn refresh_keeps_live_transcript_preview_while_next_fetch_is_pending() {
    let mut app = cli_app("pi");
    let result = transcript_completion(&mut app, "Assistant: ready");
    app.handle_fetched(result);
    assert_eq!(app.preview.as_deref(), Some("Assistant: ready"));
    // A periodic refresh re-resolves the selection; the conversation must not
    // fall back to the loading state before the next fetch returns.
    app.apply_refresh(refreshed(app.sessions.clone()));
    assert_eq!(app.preview.as_deref(), Some("Assistant: ready"));
    let result = transcript_completion(&mut app, "Assistant: updated");
    app.handle_fetched(result);
    assert_eq!(app.preview.as_deref(), Some("Assistant: updated"));
}

#[test]
fn cli_front_pane_keeps_pane_preview_over_conversation() {
    let mut app = cli_app("claude");
    // The session's own process runs in the pane: live pane output wins and
    // the transcript stays unused.
    let me = std::process::id();
    app.sessions[0].pid = Some(me);
    app.panes = vec![Pane {
        pid: me,
        ..preview_pane("%1")
    }];
    app.update_selection();
    assert!(app.pane_shows_session);
    assert!(app.selected_transcript.is_none());
    assert!(app.has_preview());
    let request = start_preview(&mut app);
    assert_eq!(request.0, "%1");
    finish_preview(&mut app, request, Some("pane screen"));
    assert_eq!(app.preview.as_deref(), Some("pane screen"));
}

#[test]
fn logos_cover_known_providers() {
    for provider in [
        "agy",
        "claude",
        "codebuddy",
        "codex",
        "dsh",
        "grok",
        "omp",
        "opencode",
        "pi",
    ] {
        assert_ne!(logo(provider), logo("unknown"), "{provider}");
    }
}

#[test]
fn next_timeout_waits_for_the_earliest_real_deadline_without_polling_in_flight() {
    let mut app = App::new(&test_ctx());
    let now = Instant::now();
    let far = now + Duration::from_secs(30);
    assert_eq!(app.next_timeout(now, None, None, None), None);
    assert_eq!(
        app.next_timeout(now, Some(far), None, None),
        Some(Duration::from_secs(30))
    );
    assert_eq!(
        app.next_timeout(now, Some(far), Some(now + Duration::from_millis(40)), None),
        Some(Duration::from_millis(40))
    );
    assert_eq!(
        app.next_timeout(now, Some(far), None, Some(now + Duration::from_millis(200))),
        Some(Duration::from_millis(200))
    );

    // Outstanding background fetches wake event_rx directly and must not shorten the timeout.
    app.in_flight = 3;
    assert_eq!(
        app.next_timeout(now, Some(far), None, None),
        Some(Duration::from_secs(30))
    );

    app.preview_pending_since = Some(now - Duration::from_millis(100));
    assert_eq!(
        app.next_timeout(now, Some(far), None, None),
        Some(PREVIEW_DEBOUNCE - Duration::from_millis(100))
    );

    // An overdue pending preview while a slow preview fetch is already in flight
    // must NOT return Duration::ZERO and spin the UI loop.
    app.preview_pending_since = Some(now - PREVIEW_DEBOUNCE * 2);
    app.preview_in_flight = Some(1);
    assert!(app.next_preview_fetch(now).is_none());
    assert!(app.preview_pending_since.is_some());
    assert_eq!(
        app.next_timeout(now, Some(far), None, None),
        Some(Duration::from_secs(30))
    );
}

#[test]
fn local_liveness_check_detects_dead_cli_agents_without_polling_persistent_ones() {
    let mut app = App::new(&test_ctx());
    assert!(!app.needs_local_liveness_check());

    // Persistent connected plugin or desktop hook does not need local liveness polling.
    let mut persistent = listed("omp", "p1", None);
    persistent.kind = SessionKind::Plugin;
    persistent.connected = true;
    let mut desktop = listed("claude", "d1", None);
    desktop.source = Source::Desktop;
    app.sessions = vec![persistent, desktop];
    assert!(!app.needs_local_liveness_check());

    // A CLI hook with a live PID needs local liveness checks and starts active.
    let mut cli = listed("codex", "c1", None);
    cli.pid = Some(std::process::id());
    app.sessions = vec![cli.clone()];
    assert!(app.needs_local_liveness_check());
    assert!(!app.has_inactive_session(crate::store::now_ms()));

    // Once that PID dies, has_inactive_session flips true immediately.
    cli.pid = Some(u32::MAX);
    app.sessions = vec![cli];
    assert!(app.has_inactive_session(crate::store::now_ms()));

    // Resumable view does not run active-list liveness checks.
    app.view = View::Resumable;
    assert!(!app.needs_local_liveness_check());
}

#[cfg(unix)]
#[test]
fn watch_subscriber_backs_off_permanently_against_pre_watch_server() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::AtomicUsize;

    let root = tempfile::tempdir().unwrap();
    let ctx = Context::for_test(root.path(), &root.path().join("agent-berth"));
    std::fs::create_dir_all(ctx.socket_path().parent().unwrap()).unwrap();
    let listener = UnixListener::bind(ctx.socket_path()).unwrap();
    listener.set_nonblocking(true).unwrap();

    let watch_attempts = Arc::new(AtomicUsize::new(0));
    let server_stop = Arc::new(AtomicBool::new(false));
    let server_attempts = watch_attempts.clone();
    let stop_srv = server_stop.clone();
    let server = thread::spawn(move || {
        while !stop_srv.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        continue;
                    }
                    if line.contains("\"ping\"") {
                        let _ = reader.get_mut().write_all(b"{\"status\":\"ok\"}\n");
                        let _ = reader.get_mut().flush();
                    } else if line.contains("\"watch\"") {
                        server_attempts.fetch_add(1, Ordering::SeqCst);
                        // Pre-Watch server fails to parse and closes the connection.
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let (tx, _rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let handle = spawn_watch_subscriber(ctx, tx, stop.clone());
    handle.join().unwrap();
    server_stop.store(true, Ordering::Release);
    server.join().unwrap();

    assert_eq!(watch_attempts.load(Ordering::SeqCst), 1);
}

#[test]
fn worker_results_and_store_updates_wake_event_rx_immediately() {
    let mut app = App::new(&test_ctx());
    app.spawn(Fetch::Transcript {
        source: transcript::Source {
            provider: "no-such-provider".into(),
            session_id: "abc".into(),
            path: None,
            root: None,
        },
        reader: Box::default(),
        details: false,
        generation: 0,
    });
    assert_eq!(app.in_flight, 1);

    let event = app
        .event_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker result should wake event_rx");
    app.apply_non_terminal_event(event);
    assert_eq!(app.in_flight, 0);

    app.event_tx.send(UiEvent::StoreChanged).unwrap();
    let event = app
        .event_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("store update should wake event_rx");
    app.apply_non_terminal_event(event);
    assert!(app.dirty);
}
