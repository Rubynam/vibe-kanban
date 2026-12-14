//! Application services (ingest, search, metrics) built on `ports/` only, never on a concrete adapter.

pub mod index_health;
pub mod index_status;
pub mod indexer;
pub mod ingest;
pub mod metrics;
pub mod query;
pub mod search;
pub mod semantic;
