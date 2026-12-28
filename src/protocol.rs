use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::store::{ListedSession, ProviderStats};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Ping,
    Notify {
        provider: String,
        payload: Value,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        persistent: bool,
    },
    List {
        resumable: bool,
        #[serde(default)]
        idle_ms: Option<u64>,
    },
    ListAll,
    ListStored,
    Stats,
    /// Blocks until the server's monotonic state sequence exceeds `since`, or
    /// until `timeout_ms` elapses. Passing `since: None` returns the current
    /// sequence immediately without blocking.
    Watch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    Remove {
        provider: String,
        session_id: String,
        /// True for `rm`, which an idle or done report must not undo. False
        /// when `resume` hides the row only until the next report; clients
        /// older than this field send it for both.
        #[serde(default)]
        manual: bool,
    },
    /// An empty memo clears the session's note.
    Memo {
        provider: String,
        session_id: String,
        memo: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Response {
    Ok {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sessions: Option<Vec<ListedSession>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stats: Option<Vec<ProviderStats>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changed: Option<bool>,
    },
    Error {
        message: String,
    },
}

impl Response {
    pub fn ok() -> Self {
        Self::Ok {
            message: None,
            sessions: None,
            stats: None,
            seq: None,
            changed: None,
        }
    }

    pub fn sessions_at(sessions: Vec<ListedSession>, seq: u64) -> Self {
        Self::Ok {
            message: None,
            sessions: Some(sessions),
            stats: None,
            seq: Some(seq),
            changed: None,
        }
    }

    pub fn stats(stats: Vec<ProviderStats>) -> Self {
        Self::Ok {
            message: None,
            sessions: None,
            stats: Some(stats),
            seq: None,
            changed: None,
        }
    }

    pub fn watched(seq: u64, changed: bool) -> Self {
        Self::Ok {
            message: None,
            sessions: None,
            stats: None,
            seq: Some(seq),
            changed: Some(changed),
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self::Error {
            message: message.into(),
        }
    }
}

#[cfg(test)]
#[path = "protocol_tests.rs"]
mod tests;
