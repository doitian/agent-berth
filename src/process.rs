pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        unix_alive(pid)
    }
    #[cfg(windows)]
    {
        windows_alive(pid)
    }
}

/// Process ids from `pid` up to its root ancestor, starting with `pid`.
pub fn ancestors(pid: u32) -> Vec<u32> {
    Table::default().ancestors(pid)
}

type Processes = std::collections::HashMap<u32, Process>;
type Children = std::collections::HashMap<u32, Vec<u32>>;

/// One process listing shared by every lookup made through it. Listing
/// spawns `ps` on unix, which costs tens of milliseconds, so callers that
/// resolve many sessions at once take it a single time; it is listed on first
/// use, so a table nobody asks runs nothing.
#[derive(Default)]
pub struct Table {
    processes: std::sync::OnceLock<Processes>,
    children: std::sync::OnceLock<Children>,
}

impl std::fmt::Debug for Table {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Table")
            .field("listed", &self.processes.get().is_some())
            .finish()
    }
}

impl Table {
    /// A table listed now rather than on first use, for building off the
    /// thread that will read it.
    pub fn snapshot() -> Self {
        let table = Self::default();
        table.children();
        table
    }

    fn processes(&self) -> &Processes {
        self.processes.get_or_init(processes)
    }

    fn children(&self) -> &Children {
        self.children.get_or_init(|| {
            let mut children = Children::new();
            for (child, process) in self.processes() {
                children.entry(process.parent).or_default().push(*child);
            }
            children
        })
    }

    /// Process ids from `pid` up to its root ancestor, starting with `pid`.
    pub fn ancestors(&self, pid: u32) -> Vec<u32> {
        if pid == 0 {
            return Vec::new();
        }
        walk_ancestors(pid, self.processes())
    }

    /// Whether the tree rooted at `pid` — including `pid` itself — contains a
    /// live process named `name`, skipping `exclude` (the caller's own pid,
    /// which would otherwise match its own pane).
    pub fn tree_contains_named(&self, pid: u32, name: &str, exclude: u32) -> bool {
        if pid == 0 {
            return false;
        }
        tree_contains(pid, name, exclude, self.processes(), self.children())
    }
}

struct Process {
    parent: u32,
    name: String,
}

/// Whether the tree rooted at `pid` — including `pid` itself — contains a
/// live process named `name`, skipping `exclude` (the caller's own pid, which
/// would otherwise match its own pane).
pub fn tree_contains_named(pid: u32, name: &str, exclude: u32) -> bool {
    Table::default().tree_contains_named(pid, name, exclude)
}

fn tree_contains(
    pid: u32,
    name: &str,
    exclude: u32,
    processes: &std::collections::HashMap<u32, Process>,
    children: &std::collections::HashMap<u32, Vec<u32>>,
) -> bool {
    let mut stack = vec![pid];
    let mut visited = std::collections::HashSet::new();
    while let Some(pid) = stack.pop() {
        if !visited.insert(pid) {
            continue;
        }
        if pid != exclude
            && processes
                .get(&pid)
                .is_some_and(|process| process_named(&process.name, name))
        {
            return true;
        }
        if let Some(kids) = children.get(&pid) {
            stack.extend(kids);
        }
    }
    false
}

pub fn ancestor_named(name: &str) -> Option<u32> {
    ancestor_named_any(&[name])
}

/// Like ancestor_named, matching the nearest ancestor with any of the names
/// while taking only one process snapshot.
pub fn ancestor_named_any(names: &[&str]) -> Option<u32> {
    let processes = processes();
    find_ancestor_any(std::process::id(), names, &processes)
}

#[cfg(test)]
fn find_ancestor(
    pid: u32,
    name: &str,
    processes: &std::collections::HashMap<u32, Process>,
) -> Option<u32> {
    find_ancestor_any(pid, &[name], processes)
}

fn find_ancestor_any(
    pid: u32,
    names: &[&str],
    processes: &std::collections::HashMap<u32, Process>,
) -> Option<u32> {
    walk_ancestors(pid, processes)
        .into_iter()
        .skip(1)
        .find(|pid| {
            processes
                .get(pid)
                .is_some_and(|process| names.iter().any(|name| process_named(&process.name, name)))
        })
}

fn process_named(process: &str, name: &str) -> bool {
    std::path::Path::new(process)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|filename| {
            filename == name || filename.eq_ignore_ascii_case(&format!("{name}.exe"))
        })
}

fn walk_ancestors(pid: u32, processes: &std::collections::HashMap<u32, Process>) -> Vec<u32> {
    let mut chain = vec![pid];
    let mut current = pid;
    while chain.len() < 256 {
        let Some(process) = processes.get(&current) else {
            break;
        };
        let parent = process.parent;
        if parent == 0 || chain.contains(&parent) {
            break;
        }
        chain.push(parent);
        current = parent;
    }
    chain
}

#[cfg(unix)]
fn processes() -> std::collections::HashMap<u32, Process> {
    let output = std::process::Command::new("ps")
        .args(["-Ao", "pid=,ppid=,comm="])
        .output();
    let mut processes = std::collections::HashMap::new();
    let Ok(output) = output else {
        return processes;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        if let Some((pid, process)) = parse_process(line) {
            processes.insert(pid, process);
        }
    }
    processes
}

#[cfg(any(unix, test))]
fn parse_process(line: &str) -> Option<(u32, Process)> {
    let (pid, rest) = line.trim_start().split_once(char::is_whitespace)?;
    let (parent, name) = rest.trim_start().split_once(char::is_whitespace)?;
    Some((
        pid.parse().ok()?,
        Process {
            parent: parent.parse().ok()?,
            name: name.trim().to_string(),
        },
    ))
}

#[cfg(windows)]
fn processes() -> std::collections::HashMap<u32, Process> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    let mut processes = std::collections::HashMap::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return processes;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&ch| ch == 0)
                    .unwrap_or(entry.szExeFile.len());
                processes.insert(
                    entry.th32ProcessID,
                    Process {
                        parent: entry.th32ParentProcessID,
                        name: String::from_utf16_lossy(&entry.szExeFile[..len]),
                    },
                );
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
    }
    processes
}

#[cfg(unix)]
fn unix_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    let result = unsafe { libc::kill(pid, 0) };
    if result == 0 {
        return true;
    }
    std::io::Error::last_os_error()
        .raw_os_error()
        .is_some_and(|code| code == libc::EPERM)
}

#[cfg(windows)]
fn windows_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        ok != 0 && code == STILL_ACTIVE as u32
    }
}

#[cfg(test)]
#[path = "process_tests.rs"]
mod tests;
