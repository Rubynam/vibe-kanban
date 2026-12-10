//! Application services (ingest, search, metrics) built on `ports/` only, never on concrete adapters.

pub mod ingest;
pub mod metrics;
pub mod query;
pub mod search;
