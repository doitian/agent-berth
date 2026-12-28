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
#[cfg(test)]
pub fn ancestors(pid: u32) -> Vec<u32> {
    if pid == 0 {
        return Vec::new();
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        walk_ancestors_with(pid, single_process)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Table::default().ancestors(pid)
    }
}

type Processes = std::collections::HashMap<u32, Process>;
type Children = std::collections::HashMap<u32, Vec<u32>>;

/// One OS process table snapshot shared by every lookup made through it.
/// Callers that resolve many sessions at once share a single table; it is
/// populated on first use, so a table nobody asks runs nothing.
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
/// while inspecting only the ancestor chain on platforms with per-PID lookup.
pub fn ancestor_named_any(names: &[&str]) -> Option<u32> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        find_ancestor_from_parent(
            std::process::id(),
            std::os::unix::process::parent_id(),
            names,
            single_process,
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let processes = processes();
        find_ancestor_any(std::process::id(), names, &processes)
    }
}

#[cfg(test)]
fn find_ancestor(
    pid: u32,
    name: &str,
    processes: &std::collections::HashMap<u32, Process>,
) -> Option<u32> {
    find_ancestor_any(pid, &[name], processes)
}

#[cfg(any(not(any(target_os = "macos", target_os = "linux")), test))]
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

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn find_ancestor_from_parent(
    self_pid: u32,
    first_parent: u32,
    names: &[&str],
    mut lookup: impl FnMut(u32) -> Option<Process>,
) -> Option<u32> {
    let mut visited = vec![self_pid];
    let mut current = first_parent;
    while current != 0 && visited.len() < 256 && !visited.contains(&current) {
        visited.push(current);
        let process = lookup(current)?;
        if names.iter().any(|name| process_named(&process.name, name)) {
            return Some(current);
        }
        current = process.parent;
    }
    None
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

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
fn walk_ancestors_with(pid: u32, mut lookup: impl FnMut(u32) -> Option<Process>) -> Vec<u32> {
    let mut chain = vec![pid];
    let mut current = pid;
    while chain.len() < 256 {
        let Some(process) = lookup(current) else {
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

#[cfg(target_os = "macos")]
fn processes() -> Processes {
    let estimated = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if estimated <= 0 {
        return Processes::new();
    }
    let mut pids: Vec<libc::pid_t> = Vec::new();
    let mut count = 0usize;
    for attempt in 0..4 {
        let capacity = (estimated as usize) * (attempt + 1) + 64;
        pids.resize(capacity, 0);
        let bytes = (capacity * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
        let ret = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        if ret <= 0 {
            return Processes::new();
        }
        count = (ret as usize).min(capacity);
        if count < capacity {
            break;
        }
    }
    let mut map = Processes::with_capacity(count);
    for &raw_pid in &pids[..count] {
        let Ok(pid) = u32::try_from(raw_pid) else {
            continue;
        };
        if pid == 0 {
            continue;
        }
        if let Some(process) = single_process(pid) {
            map.insert(pid, process);
        }
    }
    map
}

#[cfg(target_os = "macos")]
fn single_process(pid: u32) -> Option<Process> {
    let raw_pid = libc::c_int::try_from(pid).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let ret = unsafe {
        libc::proc_pidinfo(
            raw_pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if ret == size {
        let info = unsafe { info.assume_init() };
        if info.pbi_pid != pid {
            return None;
        }
        let name = c_buf_to_string(&info.pbi_name);
        let name = if name.is_empty() {
            c_buf_to_string(&info.pbi_comm)
        } else {
            name
        };
        return Some(Process {
            parent: info.pbi_ppid,
            name,
        });
    }
    let mut short = std::mem::MaybeUninit::<libc::proc_bsdshortinfo>::uninit();
    let short_size = std::mem::size_of::<libc::proc_bsdshortinfo>() as libc::c_int;
    let ret = unsafe {
        libc::proc_pidinfo(
            raw_pid,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            short.as_mut_ptr().cast(),
            short_size,
        )
    };
    if ret == short_size {
        let short = unsafe { short.assume_init() };
        if short.pbsi_pid != pid {
            return None;
        }
        return Some(Process {
            parent: short.pbsi_ppid,
            name: c_buf_to_string(&short.pbsi_comm),
        });
    }
    None
}

#[cfg(target_os = "macos")]
fn c_buf_to_string(buf: &[libc::c_char]) -> String {
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len()) };
    let len = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..len]).into_owned()
}

#[cfg(target_os = "linux")]
fn processes() -> Processes {
    let mut processes = Processes::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return processes;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .filter(|name| name.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if let Some(process) = single_process(pid) {
            processes.insert(pid, process);
        }
    }
    processes
}

#[cfg(target_os = "linux")]
fn single_process(pid: u32) -> Option<Process> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (found_pid, process) = parse_proc_stat(&stat)?;
    (found_pid == pid).then_some(process)
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat(stat: &str) -> Option<(u32, Process)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    if close <= open {
        return None;
    }
    let pid: u32 = stat[..open].trim().parse().ok()?;
    let name = stat[open + 1..close].to_string();
    let mut rest = stat[close + 1..].split_whitespace();
    let _state = rest.next()?;
    let parent: u32 = rest.next()?.parse().ok()?;
    Some((pid, Process { parent, name }))
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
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

#[cfg(any(all(unix, not(any(target_os = "macos", target_os = "linux"))), test))]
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
