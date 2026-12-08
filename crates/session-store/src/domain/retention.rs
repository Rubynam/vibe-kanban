//! Retention (AD-18): which stored sessions still exist for readers.

use super::payload::Payload;

/// Every read applies the same policy, so a session it drops is gone
/// everywhere at once.
pub trait Retention: Send + Sync {
    fn keeps(&self, session: &Payload) -> bool;
}

/// Retention is off.
pub struct KeepAll;

impl Retention for KeepAll {
    fn keeps(&self, _: &Payload) -> bool {
        true
    }
}
