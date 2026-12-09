use super::*;
use std::path::Path;

#[test]
fn quote_path_wraps_spaces() {
    if cfg!(windows) {
        assert_eq!(quote_path(Path::new("agent-berth")), "agent-berth");
        assert_eq!(
            quote_path(Path::new("C:\\tools\\agent-berth")),
            "C:/tools/agent-berth"
        );
    } else {
        assert_eq!(quote_path(Path::new("agent-berth")), "agent-berth");
        assert_eq!(
            quote_path(Path::new("/opt/my tools/agent-berth")),
            "\"/opt/my tools/agent-berth\""
        );
    }
}

#[test]
fn worktree_label_uses_folder_name_for_plain_directories() {
    for (path, expected) in [
        ("/home/me/codebase/agent-berth", "agent-berth"),
        ("/home/me/codebase/agent-berth/", "agent-berth"),
        (r"C:\Users\me\codebase\agent-berth", "agent-berth"),
        (r"\\server\share\project", "project"),
        ("project", "project"),
        ("/project", "project"),
        ("/", "/"),
        (r"C:\", "C:"),
        ("", "-"),
    ] {
        assert_eq!(worktree_label(path, None), expected, "{path}");
    }
}

#[test]
fn worktree_label_normalizes_sibling_worktrees_folder() {
    assert_eq!(
        worktree_label("/home/me/codebase/acme-platform.worktrees/feature-x", None),
        "acme-platform (feature-x)"
    );
}

#[test]
fn worktree_label_normalizes_central_worktrees_folder() {
    for path in [
        "/home/me/codebase/worktrees/acme-platform/feature-x",
        "/home/me/codebase/worktrees/acme-platform/feature-x/src",
        r"C:\Users\me\codebase\worktrees\acme-platform\feature-x",
    ] {
        assert_eq!(
            worktree_label(path, Some(Path::new("/home/me/.codex"))),
            "acme-platform (feature-x)",
            "{path}"
        );
    }
}

#[test]
fn worktree_label_normalizes_codex_worktrees_folder() {
    let codex_home = Some(Path::new("/home/me/.codex"));
    for path in [
        "/home/me/.codex/worktrees/ab12/acme-platform",
        "/home/me/.codex/worktrees/ab12/acme-platform/src",
    ] {
        assert_eq!(
            worktree_label(path, codex_home),
            "acme-platform (ab12)",
            "{path}"
        );
    }
    assert_eq!(
        worktree_label("/home/me/.codex/worktrees/ab12", codex_home),
        "ab12"
    );
    // A relocated CODEX_HOME still anchors the layout.
    assert_eq!(
        worktree_label(
            "/opt/codex/worktrees/ab12/acme-platform",
            Some(Path::new("/opt/codex"))
        ),
        "acme-platform (ab12)"
    );
    // Without the codex anchor, a two-level worktrees root reads as central.
    assert_eq!(
        worktree_label("/home/me/codebase/worktrees/ab12/acme-platform", None),
        "ab12 (acme-platform)"
    );
}

#[test]
fn worktree_label_normalizes_worktrees_inside_main_checkout() {
    assert_eq!(
        worktree_label(
            "/home/me/codebase/acme-platform/.claude/worktrees/fix-crash-a1b2c3",
            None
        ),
        "acme-platform (fix-crash-a1b2c3)"
    );
    assert_eq!(
        worktree_label(
            "/home/me/codebase/acme-platform/.claude/worktrees/fix-crash-a1b2c3/src",
            None
        ),
        "acme-platform (fix-crash-a1b2c3)"
    );
    assert_eq!(
        worktree_label(
            "/home/me/codebase/acme-platform/.worktrees/fix-crash/src",
            None
        ),
        "acme-platform (fix-crash)"
    );
    assert_eq!(
        worktree_label("/home/me/codebase/acme-platform/worktrees/fix", None),
        "acme-platform (fix)"
    );
}

#[test]
fn current_dir_matches_only_itself() {
    let cwd = std::env::current_dir().unwrap();
    assert!(is_current_dir(&cwd.display().to_string()));
    assert!(!is_current_dir(""));
    let missing = cwd.join("agent-berth-missing-dir");
    assert!(!is_current_dir(&missing.display().to_string()));
}

#[test]
fn notify_command_includes_provider() {
    let root = Path::new("/tmp/ab");
    let ctx = Context::for_test(root, Path::new("/bin/agent-berth"));
    assert_eq!(
        ctx.notify_command("claude"),
        "/bin/agent-berth notify --provider claude"
    );
}

#[test]
fn find_executable_resolves_launchable_shims() {
    let dir = tempfile::tempdir().unwrap();
    if cfg!(windows) {
        std::fs::write(dir.path().join("probe.cmd"), "").unwrap();
        assert_eq!(
            find_executable_in("probe", dir.path().as_os_str()),
            Some(dir.path().join("probe.cmd"))
        );
        // A real executable wins over the shim.
        std::fs::write(dir.path().join("probe.exe"), "").unwrap();
        assert_eq!(
            find_executable_in("probe", dir.path().as_os_str()),
            Some(dir.path().join("probe.exe"))
        );
        // An extensionless file is not launchable through CreateProcess.
        std::fs::write(dir.path().join("plain"), "").unwrap();
        assert_eq!(find_executable_in("plain", dir.path().as_os_str()), None);
    } else {
        std::fs::write(dir.path().join("probe"), "").unwrap();
        assert_eq!(
            find_executable_in("probe", dir.path().as_os_str()),
            Some(dir.path().join("probe"))
        );
    }
    assert_eq!(find_executable_in("missing", dir.path().as_os_str()), None);
}

#[test]
fn launchd_plist_lives_in_user_launch_agents() {
    let root = Path::new("/tmp/ab");
    let ctx = Context::for_test(root, Path::new("/bin/agent-berth"));
    assert_eq!(
        ctx.launchd_plist_path(),
        root.join("Library/LaunchAgents/com.agent-berth.server.plist")
    );
}
