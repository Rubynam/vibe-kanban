//! Retention (AD-18): which stored sessions still exist for readers, and which
//! go first when memory runs out.

use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::{payload::Payload, status::SessionStatus};

/// Every read applies the same policy, so a session it drops is gone
/// everywhere at once.
pub trait Retention: Send + Sync {
    fn keeps(&self, session: &Payload) -> bool;

    /// Whether every session is kept, so that a store need not ask for each.
    fn keeps_all(&self) -> bool {
        false
    }
}

/// Retention is off.
pub struct KeepAll;

impl Retention for KeepAll {
    fn keeps(&self, _: &Payload) -> bool {
        true
    }

    fn keeps_all(&self) -> bool {
        true
    }
}

/// The place of a session in the eviction order: the smallest key goes first.
/// The fields compare in the order they are declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EvictionKey {
    /// `done` sessions before `idle` and `failed` ones.
    group: u8,
    /// When the session entered its status: the oldest goes first.
    pub status_since: DateTime<Utc>,
    pub org_id: Uuid,
    pub session_id: Uuid,
}

/// Where a session is in the one eviction order of all orgs. `None` for a
/// session that is never evicted: `todo`, `pending` and `running` ones.
pub fn eviction_key(session: &Payload) -> Option<EvictionKey> {
    let group = match session.status {
        SessionStatus::Done => 0,
        SessionStatus::Idle | SessionStatus::Failed => 1,
        SessionStatus::Todo | SessionStatus::Pending | SessionStatus::Running => return None,
    };
    Some(EvictionKey {
        group,
        status_since: session.status_since,
        org_id: session.org_id,
        session_id: session.session_id,
    })
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn payload(org: u128, id: u128, status: SessionStatus, minute: u32) -> Payload {
        let since = Utc.with_ymd_and_hms(2026, 12, 9, 10, minute, 0).unwrap();
        let (org, id) = (Uuid::from_u128(org), Uuid::from_u128(id));
        Payload::chunk(org, id, Uuid::nil(), status, "x", None, since)
    }

    #[test]
    fn live_sessions_are_never_evicted() {
        use SessionStatus::*;
        for status in [Todo, Pending, Running] {
            assert_eq!(eviction_key(&payload(1, 1, status, 0)), None);
        }
        for status in [Idle, Failed, Done] {
            assert!(eviction_key(&payload(1, 1, status, 0)).is_some());
        }
    }

    #[test]
    fn done_first_then_idle_and_failed_oldest_first() {
        use SessionStatus::*;
        let sessions = [
            payload(1, 1, Idle, 1),
            payload(1, 2, Done, 9),
            payload(2, 3, Failed, 0),
            payload(1, 4, Done, 3),
            payload(1, 5, Failed, 2),
            payload(1, 6, Idle, 0),
        ];
        let mut keys: Vec<_> = sessions.iter().filter_map(eviction_key).collect();
        keys.sort();
        let order: Vec<u128> = keys.iter().map(|k| k.session_id.as_u128()).collect();
        // Idle 6 and failed 3 have the same age: the lower org goes first.
        assert_eq!(order, [4, 2, 6, 3, 1, 5]);
    }

    #[test]
    fn equal_age_goes_by_org_then_session() {
        use SessionStatus::*;
        let a = eviction_key(&payload(2, 1, Done, 0)).unwrap();
        let b = eviction_key(&payload(1, 9, Done, 0)).unwrap();
        let c = eviction_key(&payload(1, 3, Done, 0)).unwrap();
        let mut keys = [a, b, c];
        keys.sort();
        assert_eq!(keys, [c, b, a]);
    }
}
