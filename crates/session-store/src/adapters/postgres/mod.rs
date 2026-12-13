//! [`PostgresRecordStore`]: the record store that survives a restart.
//!
//! The tables are in `migrations/`. A transaction locks the `org_revision` row
//! of its org, so transactions of one org run one after another. A read that
//! needs several statements runs them on one snapshot.

mod error;
mod keywords;
mod outbox;
mod read;
mod tx;

use std::{
    collections::HashMap,
    str::FromStr,
    sync::{Arc, Mutex},
    time::Duration,
};

use secrecy::{ExposeSecret, SecretString};
use sqlx::{
    ConnectOptions, PgPool, Postgres, Transaction,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tokio::sync::OwnedMutexGuard;
use uuid::Uuid;

use self::error::{migrate_error, store_error, timed_out};
use crate::ports::RecordStoreError;

type Result<T> = std::result::Result<T, RecordStoreError>;

const MAX_CONNECTIONS: u32 = 10;
/// How long a request waits for a connection before it gets `unavailable`.
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a batch waits for the one before it.
const BATCH_TIMEOUT: Duration = Duration::from_secs(30);

type Turn = Arc<tokio::sync::Mutex<()>>;

pub struct PostgresRecordStore {
    pool: PgPool,
    instance_id: Uuid,
    /// Whose batch it is, by org. The lock on `org_revision` would do, but a
    /// batch waits for it with a connection, and so could take them all.
    turns: Mutex<HashMap<Uuid, Turn>>,
}

impl PostgresRecordStore {
    /// Connects, brings the tables and the keyword index up to date, and reads
    /// the store's id. No error quotes the URL.
    pub async fn connect(url: &SecretString) -> Result<Self> {
        let options = PgConnectOptions::from_str(url.expose_secret())
            .map_err(store_error)?
            .application_name("session-store")
            .options([
                // Only another process can make a batch wait here.
                ("lock_timeout", "30s"),
                // The best plan of a lookup depends on how common its words
                // are, so one plan for all of them would be bad.
                ("plan_cache_mode", "force_custom_plan"),
            ])
            .disable_statement_logging();
        let pool = PgPoolOptions::new()
            .max_connections(MAX_CONNECTIONS)
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .connect_with(options)
            .await
            .map_err(store_error)?;
        sqlx::migrate!().run(&pool).await.map_err(migrate_error)?;
        keywords::bring_up_to_date(&pool).await?;
        let instance_id = sqlx::query_scalar!("SELECT instance_id FROM store_meta")
            .fetch_one(&pool)
            .await
            .map_err(store_error)?;
        Ok(Self {
            pool,
            instance_id,
            turns: Mutex::default(),
        })
    }

    /// Names the stored data. Made with the database, and never changed.
    pub fn instance_id(&self) -> Uuid {
        self.instance_id
    }

    /// Waits until no other batch of the org runs. Takes no connection.
    async fn turn(&self, org_id: Uuid) -> Result<OwnedMutexGuard<()>> {
        let turn = self
            .turns
            .lock()
            .unwrap()
            .entry(org_id)
            .or_default()
            .clone();
        tokio::time::timeout(BATCH_TIMEOUT, turn.lock_owned())
            .await
            .map_err(|_| timed_out())
    }

    /// A read-only transaction whose statements all see the same moment.
    async fn snapshot(&self) -> Result<Transaction<'static, Postgres>> {
        self.pool
            .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .await
            .map_err(store_error)
    }
}
