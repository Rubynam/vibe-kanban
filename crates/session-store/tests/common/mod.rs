//! The store the contract tests run on: Postgres if
//! `SESSION_STORE_TEST_DATABASE_URL` is set, else memory. Every store made here
//! is empty, in a schema of its own, and stays behind: use a throwaway database.

#![allow(dead_code)]

use std::sync::Arc;

use session_store::{
    adapters::{in_memory::records::InMemoryRecordStore, postgres::PostgresRecordStore},
    auth::ports::SessionLocator,
    ports::RecordStore,
};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

pub trait Records: RecordStore + SessionLocator {}

impl<T: RecordStore + SessionLocator> Records for T {}

pub async fn records() -> Arc<dyn Records> {
    match empty_database().await {
        Some(url) => Arc::new(postgres(&url).await),
        None => Arc::new(InMemoryRecordStore::default()),
    }
}

pub async fn postgres(url: &str) -> PostgresRecordStore {
    PostgresRecordStore::connect(&url.into())
        .await
        .unwrap_or_else(|err| panic!("{err:?}"))
}

/// The URL of a new, empty schema. `None` if there is no test database.
pub async fn empty_database() -> Option<String> {
    let url = std::env::var("SESSION_STORE_TEST_DATABASE_URL").ok()?;
    let schema = format!("test_{}", Uuid::new_v4().simple());
    let mut conn = PgConnection::connect(&url).await.unwrap();
    let create = format!("CREATE SCHEMA {schema}");
    sqlx::query(&create).execute(&mut conn).await.unwrap();
    conn.close().await.unwrap();
    let separator = if url.contains('?') { '&' } else { '?' };
    Some(format!("{url}{separator}options[search_path]={schema}"))
}
