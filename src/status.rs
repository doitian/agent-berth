use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentEventKind {
    SessionStart,
    PromptSubmit,
    ToolStart,
    ToolComplete,
    PermissionReview,
    PermissionRequest,
    QuestionAsked,
    Notification,
    Stop,
    SessionEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AgentStatus {
    #[default]
    Idle,
    #[serde(alias = "working")]
    Running,
    Waiting,
    Done,
}

impl AgentStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Done => "done",
        }
    }

    pub fn is_busy(self) -> bool {
        matches!(self, Self::Running | Self::Waiting)
    }

    pub fn rank(self) -> u8 {
        match self {
            Self::Waiting => 0,
            Self::Running => 1,
            Self::Done => 2,
            Self::Idle => 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    #[default]
    Cli,
    Desktop,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Desktop => "desktop",
        }
    }

    pub fn from_label(value: &str) -> Self {
        if value.to_ascii_lowercase().contains("desktop") {
            Self::Desktop
        } else {
            Self::Cli
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentEvent {
    pub session_id: String,
    pub kind: AgentEventKind,
    pub source: Source,
    pub pid: Option<u32>,
    pub parent_id: Option<String>,
    pub background_running: bool,
}

impl AgentEvent {
    pub fn new(session_id: impl Into<String>, kind: AgentEventKind) -> Self {
        Self {
            session_id: session_id.into(),
            kind,
            source: Source::Cli,
            pid: None,
            parent_id: None,
            background_running: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSession {
    #[serde(default)]
    pub status: AgentStatus,
    #[serde(default)]
    pub source: Source,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub background_only: bool,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub cmdline: Vec<String>,
    #[serde(default)]
    pub created_ms: u64,
    #[serde(default)]
    pub last_report_ms: u64,
    #[serde(default)]
    pub exited: bool,
    #[serde(default)]
    pub discovered: bool,
    #[serde(default)]
    pub hooked: bool,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_path: Option<String>,
    /// Turns seen starting: every move from an idle or done status into a
    /// busy one. Monotonic, so a poller can tell a short turn from none.
    #[serde(default)]
    pub turns_started: u64,
    /// Turns seen ending: every Stop that leaves the session done, counted
    /// even when the start edge was missed.
    #[serde(default)]
    pub turns_ended: u64,
    /// Stable id of the session that started this one with `new`, as its
    /// hooks report it from the window environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegator: Option<String>,
}

impl Default for AgentSession {
    fn default() -> Self {
        Self {
            status: AgentStatus::Idle,
            source: Source::Cli,
            pid: None,
            parent_id: None,
            background_only: false,
            cwd: None,
            cmdline: Vec::new(),
            created_ms: 0,
            last_report_ms: 0,
            exited: false,
            discovered: false,
            hooked: false,
            title: None,
            transcript_path: None,
            turns_started: 0,
            turns_ended: 0,
            delegator: None,
        }
    }
}

impl AgentSession {
    pub(crate) fn same_persistent_state(&self, other: &Self) -> bool {
        self.status == other.status
            && self.source == other.source
            && self.pid == other.pid
            && self.parent_id == other.parent_id
            && self.background_only == other.background_only
            && self.cwd == other.cwd
            && self.cmdline == other.cmdline
            && self.created_ms == other.created_ms
            && (self.last_report_ms == 0) == (other.last_report_ms == 0)
            && self.exited == other.exited
            && self.discovered == other.discovered
            && self.hooked == other.hooked
            && self.title == other.title
            && self.transcript_path == other.transcript_path
            && self.turns_started == other.turns_started
            && self.turns_ended == other.turns_ended
            && self.delegator == other.delegator
    }

    pub fn apply(&mut self, event: &AgentEvent) {
        self.source = event.source;
        if event.pid.is_some() {
            self.pid = event.pid;
        }
        if event.parent_id.is_some() {
            self.parent_id = event.parent_id.clone();
        }
        let was_busy = self.status.is_busy();
        self.apply_status(event);
        if !was_busy && self.status.is_busy() {
            self.turns_started += 1;
        }
        if event.kind == AgentEventKind::Stop && !event.background_running {
            self.turns_ended += 1;
        }
    }

    /// Records a status observed outside the hook stream, such as from
    /// `claude agents --json`, counting the turn it starts or ends.
    pub fn observe(&mut self, status: AgentStatus) {
        let was_busy = self.status.is_busy();
        self.status = status;
        if !was_busy && status.is_busy() {
            self.turns_started += 1;
        } else if was_busy && !status.is_busy() {
            self.turns_ended += 1;
        }
    }

    fn apply_status(&mut self, event: &AgentEvent) {
        match event.kind {
            AgentEventKind::PromptSubmit | AgentEventKind::PermissionReview => {
                self.status = AgentStatus::Running;
                self.background_only = false;
            }
            AgentEventKind::ToolStart => {
                // A tool starting means the turn is live, even if the prompt that
                // began it never reached us.
                if matches!(self.status, AgentStatus::Idle | AgentStatus::Done) {
                    self.status = AgentStatus::Running;
                }
                if self.status == AgentStatus::Running {
                    self.background_only = false;
                }
            }
            AgentEventKind::ToolComplete => {
                if self.status == AgentStatus::Waiting {
                    self.status = AgentStatus::Running;
                }
                if self.status == AgentStatus::Running {
                    self.background_only = false;
                }
            }
            AgentEventKind::PermissionRequest | AgentEventKind::QuestionAsked => {
                self.status = AgentStatus::Waiting;
            }
            AgentEventKind::Notification => {
                if self.status == AgentStatus::Running {
                    self.status = AgentStatus::Waiting;
                }
            }
            AgentEventKind::Stop => {
                self.status = if event.background_running {
                    AgentStatus::Running
                } else {
                    AgentStatus::Done
                };
                self.background_only = event.background_running;
            }
            AgentEventKind::SessionStart | AgentEventKind::SessionEnd => {}
        }
    }
}

pub fn prune(
    sessions: &mut std::collections::BTreeMap<String, AgentSession>,
    keep: Option<&str>,
    source: Option<Source>,
    pid: Option<u32>,
) {
    sessions.retain(|sid, item| {
        if Some(sid.as_str()) == keep || item.status.is_busy() {
            return true;
        }
        if source.is_some() && Some(item.source) != source {
            return true;
        }
        item.pid != pid
    });
}

pub fn apply_event(
    sessions: &mut std::collections::BTreeMap<String, AgentSession>,
    event: AgentEvent,
) {
    let sid = event.session_id.clone();
    let kind = event.kind;
    let existing_pid = sessions.get(&sid).and_then(|item| item.pid);
    let pid = event.pid.or(existing_pid);
    if kind == AgentEventKind::SessionEnd {
        sessions.remove(&sid);
        sessions.retain(|_, child| child.parent_id.as_deref() != Some(sid.as_str()));
        return;
    }
    if kind == AgentEventKind::SessionStart {
        prune(sessions, Some(&sid), Some(event.source), pid);
        return;
    }
    if !sessions.contains_key(&sid) {
        if matches!(
            kind,
            AgentEventKind::ToolComplete | AgentEventKind::Notification
        ) {
            return;
        }
        if kind == AgentEventKind::Stop && !event.background_running {
            return;
        }
        sessions.insert(
            sid.clone(),
            AgentSession {
                created_ms: crate::store::now_ms(),
                ..AgentSession::default()
            },
        );
    }
    let parent_id;
    let source;
    let session_pid;
    {
        let item = sessions.get_mut(&sid).expect("session inserted");
        item.apply(&event);
        parent_id = item.parent_id.clone();
        source = item.source;
        session_pid = item.pid;
    }
    if parent_id.is_some() {
        if sessions
            .get(&sid)
            .is_some_and(|item| item.status == AgentStatus::Done)
        {
            sessions.remove(&sid);
        }
    } else if matches!(kind, AgentEventKind::PromptSubmit | AgentEventKind::Stop) {
        prune(sessions, Some(&sid), Some(source), session_pid);
    }
}

pub fn session_key(payload: &serde_json::Value) -> Option<String> {
    let sid = string_field(
        payload,
        &[
            "session_id",
            "sessionId",
            "conversationId",
            "conversation_id",
        ],
    );
    let agent = string_field(payload, &["agent_id", "agentId"]);
    match (sid, agent) {
        (Some(sid), Some(agent)) => Some(format!("{sid}:{agent}")),
        (None, Some(agent)) => Some(agent.to_string()),
        (Some(sid), None) => Some(sid.to_string()),
        (None, None) => None,
    }
}

pub fn string_field<'a>(payload: &'a serde_json::Value, names: &[&str]) -> Option<&'a str> {
    let obj = payload.as_object()?;
    for name in names {
        match obj.get(*name) {
            Some(serde_json::Value::String(value)) if !value.is_empty() => return Some(value),
            _ => {}
        }
    }
    None
}

pub fn u32_field(payload: &serde_json::Value, names: &[&str]) -> Option<u32> {
    let obj = payload.as_object()?;
    for name in names {
        match obj.get(*name) {
            Some(serde_json::Value::Number(n)) => {
                if let Some(v) = n.as_u64() {
                    return u32::try_from(v).ok();
                }
            }
            Some(serde_json::Value::String(s)) => {
                if let Ok(v) = s.parse() {
                    return Some(v);
                }
            }
            _ => {}
        }
    }
    None
}

pub fn title_field(payload: &serde_json::Value) -> Option<String> {
    string_field(
        payload,
        &[
            "title",
            "name",
            "thread_name",
            "session_name",
            "conversation_title",
            "display_name",
        ],
    )
    .map(str::to_string)
}

pub fn cwd_field(payload: &serde_json::Value) -> Option<String> {
    string_field(
        payload,
        &[
            "cwd",
            "workdir",
            "workDir",
            "working_directory",
            "work_dir",
            "directory",
        ],
    )
    .or_else(|| {
        payload
            .get("workspacePaths")
            .and_then(serde_json::Value::as_array)?
            .iter()
            .find_map(|item| item.as_str().filter(|path| !path.is_empty()))
    })
    .map(str::to_string)
}

#[cfg(test)]
#[path = "status_tests.rs"]
mod tests;
