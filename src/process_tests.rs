use super::*;

fn process_map(
    lines: &[&str],
) -> (
    std::collections::HashMap<u32, Process>,
    std::collections::HashMap<u32, Vec<u32>>,
) {
    let processes: std::collections::HashMap<u32, Process> = lines
        .iter()
        .filter_map(|line| parse_process(line))
        .collect();
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    for (pid, process) in &processes {
        children.entry(process.parent).or_default().push(*pid);
    }
    (processes, children)
}

#[test]
fn tree_contains_matches_root_and_descendants() {
    let (processes, children) = process_map(&[
        "50 1 sh",
        "100 50 agent-berth",
        "101 100 sleep",
        "60 1 sh",
        "110 60 codex",
    ]);
    // The pane process itself runs the match.
    assert!(tree_contains(100, "agent-berth", 0, &processes, &children));
    // A descendant of the pane runs the match.
    assert!(tree_contains(50, "agent-berth", 0, &processes, &children));
    assert!(!tree_contains(50, "codex", 0, &processes, &children));
    assert!(tree_contains(60, "codex", 0, &processes, &children));
    // The caller's own pid is skipped, so a self-match is ignored.
    assert!(!tree_contains(
        100,
        "agent-berth",
        100,
        &processes,
        &children
    ));
    // But the match still counts when it runs in a sibling of the caller.
    assert!(tree_contains(50, "agent-berth", 101, &processes, &children));
    // A cyclic process table cannot loop forever.
    let (processes, children) = process_map(&["1 2 agent-berth", "2 1 sh"]);
    assert!(tree_contains(2, "agent-berth", 0, &processes, &children));
}

#[test]
fn current_process_is_alive() {
    assert!(pid_alive(std::process::id()));
}

#[test]
fn zero_is_dead() {
    assert!(!pid_alive(0));
}

#[test]
fn finds_nearest_named_ancestor_through_wrappers() {
    let processes = [
        "100 90 agent-berth",
        "90 80 /bin/sh",
        "80 70 /opt/Codex CLI/codex",
        "70 60 node",
        "60 1 codex",
    ]
    .into_iter()
    .filter_map(parse_process)
    .collect();
    assert_eq!(find_ancestor(100, "codex", &processes), Some(80));
    assert_eq!(find_ancestor(100, "claude", &processes), None);
    assert_eq!(find_ancestor(100, "agent-berth", &processes), None);
}

#[test]
fn finds_windows_executable_and_handles_cycles() {
    let processes = ["100 90 agent-berth.exe", "90 80 cmd.exe", "80 90 CODEX.EXE"]
        .into_iter()
        .filter_map(parse_process)
        .collect();
    assert_eq!(find_ancestor(100, "codex", &processes), Some(80));
    assert_eq!(find_ancestor(100, "missing", &processes), None);
}

#[test]
fn ancestors_include_self() {
    let pid = std::process::id();
    let chain = ancestors(pid);
    assert_eq!(chain.first(), Some(&pid));
    assert!(chain.contains(&pid));
    assert!(ancestors(0).is_empty());
}

#[test]
fn ancestors_include_parent_process() {
    #[cfg(unix)]
    let mut child = std::process::Command::new("sleep")
        .arg("5")
        .spawn()
        .unwrap();
    #[cfg(windows)]
    let mut child = std::process::Command::new("ping")
        .args(["-n", "5", "127.0.0.1"])
        .spawn()
        .unwrap();
    let parent = std::process::id();
    let chain = ancestors(child.id());
    let table = Table::snapshot();
    let table_chain = table.ancestors(child.id());
    #[cfg(unix)]
    let has_sleep = table.tree_contains_named(parent, "sleep", 0);
    let _ = child.kill();
    let _ = child.wait();
    assert!(chain.contains(&parent), "{chain:?} missing {parent}");
    assert_eq!(chain, table_chain);
    #[cfg(unix)]
    assert!(has_sleep);
}

#[test]
fn parses_linux_proc_stat_with_spaces_and_parentheses_in_comm() {
    let (pid, proc_info) =
        parse_proc_stat("1234 (Web Content (1)) S 567 567 567 0 -1 4194304").unwrap();
    assert_eq!(pid, 1234);
    assert_eq!(proc_info.parent, 567);
    assert_eq!(proc_info.name, "Web Content (1)");

    let (pid, proc_info) = parse_proc_stat("42 (node-MainThread) R 1 42 1 0 -1").unwrap();
    assert_eq!(pid, 42);
    assert_eq!(proc_info.parent, 1);
    assert_eq!(proc_info.name, "node-MainThread");

    assert!(parse_proc_stat("malformed").is_none());
    assert!(parse_proc_stat("12 (unclosed S 1").is_none());
}

#[test]
fn single_pid_ancestor_walk_stops_on_match_and_handles_cycles() {
    let processes: std::collections::HashMap<u32, Process> = [
        "100 90 agent-berth",
        "90 80 /bin/sh",
        "80 70 codex",
        "70 1 init",
    ]
    .into_iter()
    .filter_map(parse_process)
    .collect();
    let mut lookups = Vec::new();
    let found = find_ancestor_from_parent(100, 90, &["codex"], |pid| {
        lookups.push(pid);
        processes.get(&pid).map(|p| Process {
            parent: p.parent,
            name: p.name.clone(),
        })
    });
    assert_eq!(found, Some(80));
    assert_eq!(lookups, vec![90, 80]);

    let cyclic: std::collections::HashMap<u32, Process> = ["100 90 a", "90 80 b", "80 90 c"]
        .into_iter()
        .filter_map(parse_process)
        .collect();
    let found = find_ancestor_from_parent(100, 90, &["missing"], |pid| {
        cyclic.get(&pid).map(|p| Process {
            parent: p.parent,
            name: p.name.clone(),
        })
    });
    assert_eq!(found, None);
}
