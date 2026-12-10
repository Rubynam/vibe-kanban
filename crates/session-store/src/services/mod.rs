//! Application services (ingest, search, metrics) built on `ports/` only, never on a concrete adapter.

pub mod ingest;
pub mod metrics;
pub mod query;
pub mod search;
