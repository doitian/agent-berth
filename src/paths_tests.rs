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

fn parts(path: &str, roots: LabelRoots<'_>) -> (String, Option<String>) {
    let label = dir_label(path, roots);
    (label.repo().into(), label.worktree().map(Into::into))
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
        assert_eq!(
            parts(path, LabelRoots::default()),
            (expected.into(), None),
            "{path}"
        );
    }
}

#[test]
fn worktree_label_normalizes_sibling_worktrees_folder() {
    assert_eq!(
        parts(
            "/home/me/codebase/acme-platform.worktrees/feature-x",
            LabelRoots::default()
        ),
        ("acme-platform".into(), Some("feature-x".into()))
    );
}

#[test]
fn worktree_label_normalizes_central_worktrees_folder() {
    let roots = LabelRoots {
        home: Some(Path::new("/home/me")),
        codex_home: Some(Path::new("/home/me/.codex")),
    };
    for path in [
        "/home/me/codebase/worktrees/acme-platform/feature-x",
        "/home/me/codebase/worktrees/acme-platform/feature-x/src",
        r"C:\Users\me\codebase\worktrees\acme-platform\feature-x",
        "/home/me/.herdr/worktrees/acme-platform/feature-x",
        "/home/me/.herdr/worktrees/acme-platform/feature-x/src",
    ] {
        assert_eq!(
            parts(path, roots),
            ("acme-platform".into(), Some("feature-x".into())),
            "{path}"
        );
    }
}

#[test]
fn worktree_label_normalizes_codex_worktrees_folder() {
    let codex_home = Some(Path::new("/home/me/.codex"));
    let roots = LabelRoots {
        home: Some(Path::new("/home/me")),
        codex_home,
    };
    for path in [
        "/home/me/.codex/worktrees/ab12/acme-platform",
        "/home/me/.codex/worktrees/ab12/acme-platform/src",
    ] {
        assert_eq!(
            parts(path, roots),
            ("acme-platform".into(), Some("ab12".into())),
            "{path}"
        );
    }
    assert_eq!(
        parts("/home/me/.codex/worktrees/ab12", roots),
        ("ab12".into(), None)
    );
    // A relocated CODEX_HOME still anchors the layout.
    assert_eq!(
        parts(
            "/opt/codex/worktrees/ab12/acme-platform",
            LabelRoots {
                home: Some(Path::new("/home/me")),
                codex_home: Some(Path::new("/opt/codex")),
            }
        ),
        ("acme-platform".into(), Some("ab12".into()))
    );
    // Without the codex anchor, a two-level worktrees root reads as central,
    // so the folder order decides the roles.
    assert_eq!(
        parts(
            "/home/me/codebase/worktrees/ab12/acme-platform",
            LabelRoots {
                home: Some(Path::new("/home/me")),
                codex_home: None,
            }
        ),
        ("ab12".into(), Some("acme-platform".into()))
    );
}

#[test]
fn worktree_label_normalizes_worktrees_inside_main_checkout() {
    let roots = LabelRoots {
        home: Some(Path::new("/home/me")),
        codex_home: Some(Path::new("/home/me/.codex")),
    };
    for (path, worktree) in [
        (
            "/home/me/codebase/acme-platform/.claude/worktrees/fix-crash-a1b2c3",
            "fix-crash-a1b2c3",
        ),
        (
            "/home/me/codebase/acme-platform/.claude/worktrees/fix-crash-a1b2c3/src",
            "fix-crash-a1b2c3",
        ),
        (
            "/home/me/codebase/acme-platform/.worktrees/fix-crash/src",
            "fix-crash",
        ),
        ("/home/me/codebase/acme-platform/worktrees/fix", "fix"),
    ] {
        assert_eq!(
            parts(path, roots),
            ("acme-platform".into(), Some(worktree.into())),
            "{path}"
        );
    }
}

#[test]
fn directory_label_reads_central_agent_worktrees_by_worktree() {
    let roots = LabelRoots {
        home: Some(Path::new("/Users/ian")),
        codex_home: Some(Path::new("/Users/ian/.codex")),
    };
    for path in [
        "/Users/ian/.herdr/worktrees/gradual-platform/SC-13512-SC-14616-cs-phase-4-integration",
        "/Users/ian/codebase/worktrees/gradual-platform/SC-13512-SC-14616-cs-phase-4-integration",
    ] {
        assert_eq!(
            parts(path, roots),
            (
                "gradual-platform".into(),
                Some("SC-13512-SC-14616-cs-phase-4-integration".into())
            ),
            "{path}"
        );
    }
}

#[test]
fn same_named_worktrees_in_different_repos_keep_distinct_roots() {
    let roots = LabelRoots::default();
    let a = dir_label("/home/me/a/proj/.worktrees/x", roots);
    let b = dir_label("/home/me/b/proj/.worktrees/x", roots);
    for label in [&a, &b] {
        assert_eq!(label.repo(), "proj");
        assert_eq!(label.worktree(), Some("x"));
    }
    assert_ne!(a.root(), b.root());
    // A subdirectory of a worktree keeps the worktree's root.
    let sub = dir_label("/home/me/a/proj/.worktrees/x/src", roots);
    assert_eq!(sub.root(), a.root());
}

#[test]
fn directory_labels_sort_worktrees_next_to_their_repo() {
    let roots = LabelRoots::default();
    let mut labels: Vec<DirLabel> = [
        "/home/me/codebase/other-repo",
        "/home/me/codebase/acme-platform.worktrees/feature-x",
        "/home/me/codebase/acme-platform",
        "/home/me/codebase/worktrees/acme-platform/review-y",
    ]
    .into_iter()
    .map(|path| dir_label(path, roots))
    .collect();
    labels.sort();
    let ordered: Vec<(&str, Option<&str>)> = labels
        .iter()
        .map(|label| (label.repo(), label.worktree()))
        .collect();
    assert_eq!(
        ordered,
        [
            ("acme-platform", None),
            ("acme-platform", Some("feature-x")),
            ("acme-platform", Some("review-y")),
            ("other-repo", None),
        ]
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
