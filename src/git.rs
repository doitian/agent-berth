use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

/// Current branch of the repository containing `cwd`, including linked worktrees.
pub fn branch(cwd: &Path) -> Option<String> {
    let git_dir = find_git_dir(cwd)?;
    branch_from_git_dir(&git_dir)
}

fn branch_from_git_dir(git_dir: &Path) -> Option<String> {
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(reference) = head.strip_prefix("ref: ") {
        let name = reference.strip_prefix("refs/heads/").unwrap_or(reference);
        return Some(name.to_string());
    }
    if head.is_empty() {
        return None;
    }
    Some(head.chars().take(8).collect())
}

/// One-line repository summary for the details pane.
#[derive(Debug, Clone)]
pub struct RepoInfo {
    pub branch: String,
    pub status: RepoStatus,
    /// `owner/repo` when a remote points at GitHub.
    pub github: Option<String>,
}

pub fn repo_info(cwd: &Path) -> Option<RepoInfo> {
    let git_dir = find_git_dir(cwd)?;
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["status", "--porcelain=v2", "--branch", "--show-stash"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let status = parse_porcelain(&String::from_utf8_lossy(&output.stdout));
    let branch = branch_from_git_dir(&git_dir).unwrap_or_else(|| "-".into());
    let github = github_remote_for_git_dir(cwd, &git_dir);
    Some(RepoInfo {
        branch,
        status,
        github,
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoStatus {
    pub conflicted: bool,
    pub stashed: bool,
    pub deleted: bool,
    pub renamed: bool,
    pub modified: bool,
    pub staged: bool,
    pub untracked: bool,
    pub tracking: Option<(u32, u32)>,
}

fn parse_porcelain(text: &str) -> RepoStatus {
    let mut state = RepoStatus::default();
    for line in text.lines() {
        if let Some(ab) = line.strip_prefix("# branch.ab ") {
            let mut parts = ab.split_whitespace();
            if let (Some(ahead), Some(behind)) = (parts.next(), parts.next())
                && let (Some(ahead), Some(behind)) =
                    (ahead.strip_prefix('+'), behind.strip_prefix('-'))
                && let (Ok(ahead), Ok(behind)) = (ahead.parse(), behind.parse())
            {
                state.tracking = Some((ahead, behind));
            }
        } else if let Some(count) = line.strip_prefix("# stash ") {
            state.stashed = count.parse::<u32>().is_ok_and(|count| count > 0);
        } else if line.starts_with("u ") {
            state.conflicted = true;
        } else if line.starts_with("? ") {
            state.untracked = true;
        } else if line.starts_with("1 ") || line.starts_with("2 ") {
            let Some(xy) = line.split_whitespace().nth(1) else {
                continue;
            };
            let [index, worktree] = xy.as_bytes() else {
                continue;
            };
            state.staged |= *index != b'.';
            state.modified |= matches!(worktree, b'M' | b'T');
            state.deleted |= xy.contains('D');
            state.renamed |= xy.contains('R');
        }
    }
    state
}

#[derive(Clone, PartialEq, Eq)]
struct FileStamp {
    mtime: SystemTime,
    len: u64,
}

#[derive(Clone)]
struct CachedRemote {
    config: Option<FileStamp>,
    worktree_config: Option<FileStamp>,
    github: Option<String>,
}

static REMOTE_CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedRemote>>> = OnceLock::new();

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        mtime: meta.modified().ok()?,
        len: meta.len(),
    })
}

fn common_git_dir(git_dir: &Path) -> PathBuf {
    let Ok(text) = std::fs::read_to_string(git_dir.join("commondir")) else {
        return git_dir.to_path_buf();
    };
    let target = text.trim();
    if target.is_empty() {
        return git_dir.to_path_buf();
    }
    let path = PathBuf::from(target);
    if path.is_absolute() {
        path
    } else {
        git_dir.join(path)
    }
}

fn github_remote_for_git_dir(cwd: &Path, git_dir: &Path) -> Option<String> {
    let common_dir = common_git_dir(git_dir);
    let config_path = common_dir.join("config");
    let worktree_config_path = (common_dir != git_dir).then(|| git_dir.join("config.worktree"));
    let config_stamp = file_stamp(&config_path);
    let worktree_stamp = worktree_config_path.as_deref().and_then(file_stamp);

    let cache = REMOTE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if config_stamp.is_some()
        && let Ok(guard) = cache.lock()
        && let Some(entry) = guard.get(git_dir)
        && entry.config == config_stamp
        && entry.worktree_config == worktree_stamp
    {
        return entry.github.clone();
    }

    let mut origin = None;
    let mut origin_unparsed = false;
    let mut fallback = None;
    let mut other_unparsed = false;
    let mut has_include = false;
    // Worktree config overrides shared config when extensions.worktreeConfig is enabled.
    if let Some(wt_path) = worktree_config_path.as_deref()
        && let Ok(text) = std::fs::read_to_string(wt_path)
    {
        let parsed = parse_github_remote_from_config(&text);
        has_include |= parsed.has_include;
        origin = parsed.origin;
        origin_unparsed |= parsed.origin_unparsed;
        fallback = parsed.fallback;
        other_unparsed |= parsed.other_unparsed;
    }
    if origin.is_none()
        && let Ok(text) = std::fs::read_to_string(&config_path)
    {
        let parsed = parse_github_remote_from_config(&text);
        has_include |= parsed.has_include;
        if parsed.origin.is_some() {
            origin = parsed.origin;
        }
        origin_unparsed |= parsed.origin_unparsed;
        if fallback.is_none() {
            fallback = parsed.fallback;
        }
        other_unparsed |= parsed.other_unparsed;
    }
    // Fall back to `git remote -v` when a configured origin (or any remote when
    // no origin is parsed) didn't parse directly as GitHub, or when an include
    // is present, so global `url.<base>.insteadOf` rewrites still resolve.
    let github = if let Some(repo) = origin {
        Some(repo)
    } else if origin_unparsed || other_unparsed || has_include {
        github_remote_cmd(cwd)
    } else {
        fallback
    };

    if config_stamp.is_some()
        && let Ok(mut guard) = cache.lock()
    {
        guard.insert(
            git_dir.to_path_buf(),
            CachedRemote {
                config: config_stamp,
                worktree_config: worktree_stamp,
                github: github.clone(),
            },
        );
    }
    github
}

struct ParsedConfigRemotes {
    origin: Option<String>,
    origin_unparsed: bool,
    fallback: Option<String>,
    other_unparsed: bool,
    has_include: bool,
}

fn parse_github_remote_from_config(text: &str) -> ParsedConfigRemotes {
    let mut current_remote: Option<&str> = None;
    let mut origin = None;
    let mut origin_unparsed = false;
    let mut fallback = None;
    let mut other_unparsed = false;
    let mut has_include = false;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            current_remote = None;
            if let Some(end) = header.rfind(']') {
                let inner = header[..end].trim();
                let mut parts = inner.splitn(2, char::is_whitespace);
                let section = parts.next().unwrap_or("");
                if section.eq_ignore_ascii_case("include")
                    || section.eq_ignore_ascii_case("includeif")
                {
                    has_include = true;
                } else if section.eq_ignore_ascii_case("remote")
                    && let Some(rest) = parts.next()
                {
                    let rest = rest.trim();
                    if let Some(name) = rest.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                        current_remote = Some(name);
                    }
                }
            }
            continue;
        }
        let Some(remote_name) = current_remote else {
            continue;
        };
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("url") {
            continue;
        }
        let url = unquote_git_config_value(value);
        if let Some(repo) = parse_github_url(&url) {
            if remote_name == "origin" {
                origin = Some(repo);
                break;
            }
            fallback.get_or_insert(repo);
        } else if remote_name == "origin" {
            origin_unparsed = true;
        } else {
            other_unparsed = true;
        }
    }

    ParsedConfigRemotes {
        origin,
        origin_unparsed,
        fallback,
        other_unparsed,
        has_include,
    }
}

fn unquote_git_config_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in raw.trim().chars() {
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' | ';' if !in_quotes => break,
            _ => out.push(ch),
        }
    }
    out.trim_end().to_string()
}

fn github_remote_cmd(cwd: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["remote", "-v"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut fallback = None;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.split_whitespace();
        let (Some(name), Some(url)) = (fields.next(), fields.next()) else {
            continue;
        };
        let Some(repo) = parse_github_url(url) else {
            continue;
        };
        if name == "origin" {
            return Some(repo);
        }
        fallback.get_or_insert(repo);
    }
    fallback
}

fn parse_github_url(url: &str) -> Option<String> {
    let path = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.split_once("github.com/").map(|(_, rest)| rest))?;
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    let (owner, repo) = path.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn find_git_dir(cwd: &Path) -> Option<PathBuf> {
    let mut dir = cwd;
    loop {
        let candidate = dir.join(".git");
        if candidate.is_dir() {
            return Some(candidate);
        }
        if candidate.is_file() {
            let text = std::fs::read_to_string(&candidate).ok()?;
            let target = text.trim().strip_prefix("gitdir:")?.trim();
            let target = PathBuf::from(target);
            return Some(if target.is_absolute() {
                target
            } else {
                dir.join(target)
            });
        }
        dir = dir.parent()?;
    }
}

#[cfg(test)]
#[path = "git_tests.rs"]
mod tests;
