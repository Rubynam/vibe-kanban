//! AD-6 session status machine: the single source of transition legality.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Lifecycle status of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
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
    pub const ALL: [SessionStatus; 6] = [
        Self::Todo,
        Self::Pending,
        Self::Running,
        Self::Idle,
        Self::Failed,
        Self::Done,
    ];

    /// The snake_case wire name.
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
}

impl std::fmt::Display for SessionStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

fn status_or_none(s: &Option<SessionStatus>) -> &'static str {
    s.map_or("none", SessionStatus::as_str)
}

/// Whether a transition followed the machine or was forced by a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionKind {
    Normal,
    Resync,
}

/// One applied status change. `at` is the caller-supplied local event time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateTransition {
    pub from: Option<SessionStatus>,
    pub to: SessionStatus,
    pub at: DateTime<Utc>,
    pub kind: TransitionKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StatusError {
    #[error("illegal status transition from {} to {to}", status_or_none(from))]
    IllegalTransition {
        from: Option<SessionStatus>,
        to: SessionStatus,
    },
}

/// `true` when `from → to` is in the AD-6 table. `None` means "session created".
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

/// Applies a normal transition, rejecting anything outside the AD-6 table.
pub fn transition(
    from: Option<SessionStatus>,
    to: SessionStatus,
    at: DateTime<Utc>,
) -> Result<StateTransition, StatusError> {
    if can_transition(from, to) {
        Ok(StateTransition {
            from,
            to,
            at,
            kind: TransitionKind::Normal,
        })
    } else {
        Err(StatusError::IllegalTransition { from, to })
    }
}

/// A status snapshot sets any status directly and is recorded as a resync.
pub fn snapshot(
    from: Option<SessionStatus>,
    to: SessionStatus,
    at: DateTime<Utc>,
) -> StateTransition {
    StateTransition {
        from,
        to,
        at,
        kind: TransitionKind::Resync,
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::{SessionStatus::*, *};

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 2, 10, 0, 0).unwrap()
    }

    #[test]
    fn full_transition_table() {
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
        let froms = std::iter::once(None).chain(SessionStatus::ALL.into_iter().map(Some));
        let mut checked = 0;
        for from in froms {
            for to in SessionStatus::ALL {
                let expected = legal.contains(&(from, to));
                assert_eq!(can_transition(from, to), expected, "{from:?} -> {to:?}");
                match transition(from, to, t0()) {
                    Ok(tr) => {
                        assert!(expected);
                        assert_eq!(tr.from, from);
                        assert_eq!(tr.to, to);
                        assert_eq!(tr.at, t0());
                        assert_eq!(tr.kind, TransitionKind::Normal);
                    }
                    Err(e) => {
                        assert!(!expected);
                        assert_eq!(e, StatusError::IllegalTransition { from, to });
                    }
                }
                checked += 1;
            }
        }
        assert_eq!(checked, 7 * 6);
    }

    #[test]
    fn matrix_rows() {
        assert_eq!(
            transition(None, Todo, t0()).unwrap().kind,
            TransitionKind::Normal
        );
        assert!(matches!(
            transition(None, Running, t0()),
            Err(StatusError::IllegalTransition {
                from: None,
                to: Running
            })
        ));
        assert!(transition(Some(Running), Running, t0()).is_ok());
        assert!(transition(Some(Done), Pending, t0()).is_err());
        assert!(transition(Some(Pending), Done, t0()).is_err());
        for to in SessionStatus::ALL {
            assert!(!can_transition(Some(Done), to), "done is terminal");
        }
    }

    #[test]
    fn snapshot_is_resync_from_current() {
        let tr = snapshot(Some(Done), Running, t0());
        assert_eq!(
            tr,
            StateTransition {
                from: Some(Done),
                to: Running,
                at: t0(),
                kind: TransitionKind::Resync,
            }
        );
    }

    #[test]
    fn error_message_uses_wire_names() {
        let err = transition(Some(Running), Todo, t0()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "illegal status transition from running to todo"
        );
        let err = transition(None, Done, t0()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "illegal status transition from none to done"
        );
        for s in SessionStatus::ALL {
            assert_eq!(serde_json::to_string(&s).unwrap(), format!("\"{s}\""));
        }
    }

    #[test]
    fn status_json_round_trip() {
        let names = ["todo", "pending", "running", "idle", "failed", "done"];
        for (s, name) in SessionStatus::ALL.into_iter().zip(names) {
            let json = serde_json::to_string(&s).unwrap();
            assert_eq!(json, format!("\"{name}\""));
            let back: SessionStatus = serde_json::from_str(&json).unwrap();
            assert_eq!(back, s);
        }
        assert!(serde_json::from_str::<SessionStatus>("\"Running\"").is_err());
    }
}
