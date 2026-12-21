use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

const APP: &str = "agent-berth";
const PIPE: &str = "agent-berth";
pub const LAUNCHD_LABEL: &str = "com.agent-berth.server";

#[derive(Debug, Clone)]
pub struct Context {
    pub home: PathBuf,
    pub xdg_config_home: PathBuf,
    pub xdg_runtime_dir: PathBuf,
    pub state_dir: PathBuf,
    pub gemini_dir: PathBuf,
    pub claude_config_dir: PathBuf,
    pub codebuddy_config_dir: PathBuf,
    pub codex_home: PathBuf,
    pub grok_home: PathBuf,
    pub dsh_home: PathBuf,
    pub omp_dir: PathBuf,
    pub pi_dir: PathBuf,
    pub appdata: Option<PathBuf>,
    pub berth_bin: PathBuf,
    pub socket_override: Option<String>,
}

impl Context {
    pub fn from_env() -> Result<Self> {
        let home = home_dir()?;
        let xdg_config_home = env_path("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        let xdg_runtime_dir = env_path("XDG_RUNTIME_DIR").unwrap_or_else(|| {
            #[cfg(windows)]
            {
                env_path("TEMP").unwrap_or_else(|| home.join("AppData/Local/Temp"))
            }
            #[cfg(not(windows))]
            {
                std::env::temp_dir()
            }
        });
        let state_dir = env_path("XDG_STATE_HOME")
            .map(|p| p.join(APP))
            .or_else(|| env_path("LOCALAPPDATA").map(|p| p.join(APP)))
            .unwrap_or_else(|| home.join(".local/state").join(APP));
        Ok(Self {
            gemini_dir: env_path("ANTIGRAVITY_GEMINI_DIR").unwrap_or_else(|| home.join(".gemini")),
            claude_config_dir: env_path("CLAUDE_CONFIG_DIR")
                .unwrap_or_else(|| home.join(".claude")),
            codebuddy_config_dir: env_path("CODEBUDDY_CONFIG_DIR")
                .unwrap_or_else(|| home.join(".codebuddy")),
            codex_home: env_path("CODEX_HOME").unwrap_or_else(|| home.join(".codex")),
            grok_home: env_path("GROK_HOME").unwrap_or_else(|| home.join(".grok")),
            dsh_home: env_path("DSH_HOME").unwrap_or_else(|| home.join(".dsh")),
            omp_dir: env_path("OMP_CODING_AGENT_DIR")
                .unwrap_or_else(|| home.join(".omp").join("agent")),
            pi_dir: env_path("PI_CODING_AGENT_DIR")
                .unwrap_or_else(|| home.join(".pi").join("agent")),
            appdata: env_path("APPDATA"),
            berth_bin: env::current_exe().unwrap_or_else(|_| PathBuf::from(APP)),
            socket_override: env::var("AGENT_BERTH_SOCK").ok(),
            home,
            xdg_config_home,
            xdg_runtime_dir,
            state_dir,
        })
    }

    pub fn db_path(&self) -> PathBuf {
        self.state_dir.join("state.redb")
    }

    pub fn label_roots(&self) -> LabelRoots<'_> {
        LabelRoots {
            home: Some(&self.home),
            codex_home: Some(&self.codex_home),
        }
    }

    pub fn json_legacy_path(&self) -> PathBuf {
        self.state_dir.join("state.json")
    }

    pub fn pid_path(&self) -> PathBuf {
        self.state_dir.join("server.pid")
    }

    pub fn socket_path(&self) -> PathBuf {
        if let Some(value) = &self.socket_override {
            return PathBuf::from(value);
        }
        self.xdg_runtime_dir.join("agent-berth.sock")
    }

    pub fn pipe_name(&self) -> String {
        self.socket_override
            .clone()
            .unwrap_or_else(|| PIPE.to_string())
    }

    pub fn endpoint_display(&self) -> String {
        #[cfg(windows)]
        {
            format!(r"\\.\pipe\{}", self.pipe_name())
        }
        #[cfg(unix)]
        {
            self.socket_path().display().to_string()
        }
    }

    pub fn opencode_plugin_dir(&self) -> PathBuf {
        self.xdg_config_home.join("opencode").join("plugins")
    }

    pub fn systemd_unit_path(&self) -> PathBuf {
        self.xdg_config_home
            .join("systemd")
            .join("user")
            .join("agent-berth.service")
    }

    pub fn launchd_plist_path(&self) -> PathBuf {
        self.home
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{LAUNCHD_LABEL}.plist"))
    }

    pub fn quote_bin(&self) -> String {
        quote_path(&self.berth_bin)
    }

    pub fn notify_command(&self, provider: &str) -> String {
        format!("{} notify --provider {provider}", self.quote_bin())
    }
}

pub fn home_dir() -> Result<PathBuf> {
    env_path("HOME")
        .or_else(|| env_path("USERPROFILE"))
        .context("HOME or USERPROFILE is not set")
}

/// Where tool-managed worktree roots live, so their layouts are recognized
/// rather than guessed from folder names alone.
#[derive(Debug, Clone, Copy, Default)]
pub struct LabelRoots<'a> {
    pub home: Option<&'a Path>,
    pub codex_home: Option<&'a Path>,
}

/// A working directory as the repo it belongs to and, for git worktrees, its
/// checkout name. Sorting uses `repo` then `worktree` so a repo and its
/// worktrees stay together.
#[derive(Debug, Clone)]
pub struct DirLabel {
    repo: String,
    /// Path that identifies the checkout, so same-named directories at
    /// different places stay apart.
    root: String,
    worktree: Option<String>,
}

impl DirLabel {
    fn plain(name: &str, root: String) -> Self {
        Self {
            repo: name.into(),
            root,
            worktree: None,
        }
    }

    fn with_worktree(repo: &str, worktree: &str, root: String) -> Self {
        Self {
            repo: repo.into(),
            root,
            worktree: Some(worktree.into()),
        }
    }

    pub fn repo(&self) -> &str {
        &self.repo
    }

    pub fn worktree(&self) -> Option<&str> {
        self.worktree.as_deref()
    }

    pub fn root(&self) -> &str {
        &self.root
    }
}

impl PartialEq for DirLabel {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for DirLabel {}

impl PartialOrd for DirLabel {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DirLabel {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (&self.repo, &self.worktree, &self.root).cmp(&(&other.repo, &other.worktree, &other.root))
    }
}

pub fn dir_label(path: &str, roots: LabelRoots<'_>) -> DirLabel {
    let normalized = path.replace('\\', "/");
    let components: Vec<&str> = normalized.split('/').filter(|c| !c.is_empty()).collect();
    let Some(&dir) = components.last() else {
        return DirLabel::plain(
            if normalized.contains('/') { "/" } else { "-" },
            path.into(),
        );
    };
    if let Some(label) = roots
        .codex_home
        .and_then(|home| codex_dir_label(&components, home))
    {
        return label;
    }
    let Some(wt) = components[..components.len() - 1]
        .iter()
        .rposition(|c| is_worktrees_dir(c))
    else {
        return DirLabel::plain(dir, path_prefix(&components, components.len() - 1));
    };
    let name = components[wt];
    let worktree = components.get(wt + 1).copied().unwrap_or(dir);
    let worktree_end = (wt + 1).min(components.len() - 1);
    if name.len() > ".worktrees".len() && name.ends_with(".worktrees") {
        let base = &name[..name.len() - ".worktrees".len()];
        return DirLabel::with_worktree(base, worktree, path_prefix(&components, worktree_end));
    }
    // Inside a checkout the repo names the worktrees dir's parent; a dot dir
    // directly under $HOME, such as ~/.herdr, hosts a central root instead.
    let nested = name.starts_with('.')
        || wt.checked_sub(1).is_some_and(|index| {
            components[index].starts_with('.') && !is_tool_home(&components, wt, roots.home)
        });
    // Central worktree root, e.g. ~/codebase/worktrees/<repo>/<worktree>.
    if !nested
        && let (Some(&repo), Some(&wt_name)) = (components.get(wt + 1), components.get(wt + 2))
    {
        return DirLabel::with_worktree(repo, wt_name, path_prefix(&components, wt + 2));
    }
    match components[..wt]
        .iter()
        .rev()
        .copied()
        .find(|c| !c.starts_with('.'))
    {
        Some(main) => {
            DirLabel::with_worktree(main, worktree, path_prefix(&components, worktree_end))
        }
        None => DirLabel::plain(dir, path_prefix(&components, components.len() - 1)),
    }
}

fn path_prefix(components: &[&str], end: usize) -> String {
    format!("/{}", components[..=end].join("/"))
}

fn is_worktrees_dir(component: &str) -> bool {
    component == "worktrees" || component.ends_with(".worktrees")
}

fn is_tool_home(components: &[&str], wt: usize, home: Option<&Path>) -> bool {
    let Some(home) = home else { return false };
    let home = home.display().to_string().replace('\\', "/");
    let home: Vec<&str> = home.split('/').filter(|c| !c.is_empty()).collect();
    wt == home.len() + 1
        && components[..home.len()] == home[..]
        && components[home.len()].starts_with('.')
}

/// Codex keeps repo-named checkouts under `$CODEX_HOME/worktrees/<id>/<repo>`.
fn codex_dir_label(components: &[&str], codex_home: &Path) -> Option<DirLabel> {
    let home = codex_home.display().to_string().replace('\\', "/");
    let home: Vec<&str> = home.split('/').filter(|c| !c.is_empty()).collect();
    if home.is_empty()
        || components.len() <= home.len()
        || components[..home.len()] != home[..]
        || components[home.len()] != "worktrees"
    {
        return None;
    }
    let id = *components.get(home.len() + 1)?;
    Some(match components.get(home.len() + 2) {
        Some(repo) => DirLabel::with_worktree(
            repo,
            id,
            path_prefix(components, (home.len() + 2).min(components.len() - 1)),
        ),
        None => DirLabel::plain(id, path_prefix(components, components.len() - 1)),
    })
}

/// Environment variable `new` sets in an agent's window to the stable id of
/// the session that started it, which hooks and plugins report back.
pub const DELEGATOR_ENV: &str = "AGENT_BERTH_DELEGATOR";

pub fn env_path(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn quote_path(path: &Path) -> String {
    let text = path.display().to_string();
    // Hook commands run under bash (claude), cmd (grok), or codex's own
    // command splitting. An unquoted forward-slash path works in all of them:
    // bash mangles unquoted backslashes, and codex cannot parse quoted paths.
    // Paths containing spaces are not supported on Windows.
    if cfg!(windows) {
        return text.replace('\\', "/");
    }
    if text.chars().any(|ch| ch.is_whitespace() || ch == '"') {
        format!("\"{}\"", text.replace('"', "\\\""))
    } else {
        text
    }
}

pub fn is_current_dir(cwd: &str) -> bool {
    if cwd.is_empty() {
        return false;
    }
    let Ok(current) = env::current_dir() else {
        return false;
    };
    normalize(&current) == normalize(Path::new(cwd))
}

fn normalize(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub fn on_path(name: &str) -> bool {
    let Some(path) = env::var_os("PATH") else {
        return false;
    };
    let exts: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat", ".com"]
    } else {
        &[""]
    };
    env::split_paths(&path).any(|dir| {
        exts.iter().any(|ext| {
            let candidate = dir.join(format!("{name}{ext}"));
            candidate.is_file()
        })
    })
}

/// The first file on PATH that `name` can spawn. npm installs `.cmd` shims on
/// Windows, which `Command::new(name)` cannot resolve because CreateProcess
/// only appends `.exe`.
pub fn find_executable(name: &str) -> Option<PathBuf> {
    find_executable_in(name, &env::var_os("PATH")?)
}

fn find_executable_in(name: &str, path: &OsStr) -> Option<PathBuf> {
    let exts: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat", ".com"]
    } else {
        &[""]
    };
    env::split_paths(path).find_map(|dir| {
        exts.iter().find_map(|ext| {
            let candidate = dir.join(format!("{name}{ext}"));
            candidate.is_file().then_some(candidate)
        })
    })
}

#[cfg(test)]
impl Context {
    pub fn for_test(root: &Path, bin: &Path) -> Self {
        Self {
            home: root.to_path_buf(),
            xdg_config_home: root.join("config"),
            xdg_runtime_dir: root.join("run"),
            state_dir: root.join("state"),
            gemini_dir: root.join("gemini"),
            claude_config_dir: root.join("claude"),
            codebuddy_config_dir: root.join("codebuddy"),
            codex_home: root.join("codex"),
            grok_home: root.join("grok"),
            dsh_home: root.join("dsh"),
            omp_dir: root.join("omp"),
            pi_dir: root.join("pi"),
            appdata: Some(root.join("appdata")),
            berth_bin: bin.to_path_buf(),
            socket_override: Some(
                #[cfg(windows)]
                format!("agent-berth-test-{}", std::process::id()),
                #[cfg(unix)]
                root.join("run")
                    .join("agent-berth.sock")
                    .display()
                    .to_string(),
            ),
        }
    }
}

#[cfg(test)]
#[path = "paths_tests.rs"]
mod tests;
