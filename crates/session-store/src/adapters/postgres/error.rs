//! Turns database errors into port errors. A message from Postgres can quote a
//! value, which can be session text, so only its code and the names in it go on.

use anyhow::anyhow;
use sqlx::{Error, migrate::MigrateError};

use crate::ports::RecordStoreError;

pub(super) fn store_error(err: Error) -> RecordStoreError {
    match &err {
        Error::Database(db) => {
            let code = db.code().unwrap_or_default();
            let source = anyhow!(
                "postgres error {code}, table {}, constraint {}",
                db.table().unwrap_or("none"),
                db.constraint().unwrap_or("none"),
            );
            if is_temporary(&code) {
                RecordStoreError::Unavailable(source)
            } else {
                RecordStoreError::Other(source)
            }
        }
        Error::Io(io) => RecordStoreError::Unavailable(anyhow!("postgres: {}", io.kind())),
        Error::Tls(_) => RecordStoreError::Unavailable(anyhow!("postgres: TLS failed")),
        Error::PoolTimedOut => {
            RecordStoreError::Unavailable(anyhow!("postgres: no connection in time"))
        }
        Error::PoolClosed | Error::WorkerCrashed => {
            RecordStoreError::Unavailable(anyhow!("postgres: connection closed"))
        }
        Error::Configuration(_) => RecordStoreError::Other(anyhow!("postgres: invalid URL")),
        Error::RowNotFound => RecordStoreError::Other(anyhow!("postgres: row not found")),
        Error::ColumnDecode { index, .. } => {
            RecordStoreError::Other(anyhow!("postgres: cannot read column {index}"))
        }
        _ => RecordStoreError::Other(anyhow!("postgres: unexpected failure")),
    }
}

/// The batches of the same org before this one took too long.
pub(super) fn timed_out() -> RecordStoreError {
    RecordStoreError::Unavailable(anyhow!("postgres: the org is busy"))
}

/// Whether the same request may succeed later: the connection failed, the
/// server is out of resources, starting, stopping, read-only after a failover
/// or failing to use its disk, or a lock was not free.
fn is_temporary(code: &str) -> bool {
    ["08", "53", "57P", "58", "40"]
        .iter()
        .any(|class| code.starts_with(class))
        || ["25006", "55P03"].contains(&code)
}

pub(super) fn migrate_error(err: MigrateError) -> RecordStoreError {
    match err {
        MigrateError::Execute(err) | MigrateError::ExecuteMigration(err, _) => store_error(err),
        // The others name versions, not data.
        err => RecordStoreError::Other(anyhow!("migration failed: {err}")),
    }
}

/// A row that this code could not have written.
pub(super) fn corrupt(what: &str) -> RecordStoreError {
    RecordStoreError::Other(anyhow!("postgres: invalid {what}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_passing_failures_are_temporary() {
        for code in [
            "08006", "53300", "57P01", "57P03", "58030", "25006", "40001", "55P03",
        ] {
            assert!(is_temporary(code), "{code}");
        }
        for code in ["23503", "22021", "42P01", "28P01", ""] {
            assert!(!is_temporary(code), "{code}");
        }
    }
}
