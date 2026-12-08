//! Application services (ingest, search) built on `ports/` only, never on concrete adapters.

pub mod ingest;
pub mod query;
pub mod search;
