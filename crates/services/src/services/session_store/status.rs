//! A local mirror of the AD-6 status machine of session-store
//! (`crates/session-store/src/domain/status.rs`), and the status a local
//! session is in.

use chrono::{DateTime, Utc};
use db::models::session_store::{StoreProcess, StoreSession};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Todo,
    Pending,
    Running,
    Idle,
    Failed,
    Done,
}

impl SessionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Idle => "idle",
            Self::Failed => "failed",
            Self::Done => "done",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "todo" => Self::Todo,
            "pending" => Self::Pending,
            "running" => Self::Running,
            "idle" => Self::Idle,
            "failed" => Self::Failed,
            "done" => Self::Done,
            _ => return None,
        })
    }
}

/// `true` when `from → to` is in the AD-6 table. `None` means "created".
pub fn can_transition(from: Option<SessionStatus>, to: SessionStatus) -> bool {
    use SessionStatus::*;
    matches!(
        (from, to),
        (None, Todo)
            | (Some(Todo), Pending)
            | (Some(Pending), Running)
            | (Some(Running), Running | Idle | Failed)
            | (Some(Idle | Failed), Pending)
            | (Some(Idle | Failed | Todo), Done)
    )
}

/// The status of a local session and when it entered it: archived → `done`;
/// else by the latest coding-agent process; none → `todo`.
pub fn derive(
    session: &StoreSession,
    latest: Option<&StoreProcess>,
) -> (SessionStatus, DateTime<Utc>) {
    if session.archived {
        return (SessionStatus::Done, session.workspace_updated_at);
    }
    let Some(process) = latest else {
        return (SessionStatus::Todo, session.created_at);
    };
    let finished_at = process.completed_at.unwrap_or(process.updated_at);
    match process.status.as_str() {
        "running" => (SessionStatus::Running, process.created_at),
        "completed" => (SessionStatus::Idle, finished_at),
        _ => (SessionStatus::Failed, finished_at),
    }
}

#[cfg(test)]
mod tests {
    use super::{SessionStatus::*, *};

    #[test]
    fn matches_the_ad6_table() {
        let legal: &[(Option<SessionStatus>, SessionStatus)] = &[
            (None, Todo),
            (Some(Todo), Pending),
            (Some(Pending), Running),
            (Some(Running), Running),
            (Some(Running), Idle),
            (Some(Running), Failed),
            (Some(Idle), Pending),
            (Some(Failed), Pending),
            (Some(Idle), Done),
            (Some(Failed), Done),
            (Some(Todo), Done),
        ];
        let all = [Todo, Pending, Running, Idle, Failed, Done];
        for from in std::iter::once(None).chain(all.into_iter().map(Some)) {
            for to in all {
                assert_eq!(can_transition(from, to), legal.contains(&(from, to)));
            }
        }
        for s in all {
            assert_eq!(SessionStatus::parse(s.as_str()), Some(s));
        }
    }
}
