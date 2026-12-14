//! The store the contract tests run on: Postgres if
//! `SESSION_STORE_TEST_DATABASE_URL` is set, else memory. Every store made here
//! is empty, in a schema of its own, and stays behind: use a throwaway database.
//! The same goes for Qdrant and `SESSION_STORE_TEST_QDRANT_URL`.

#![allow(dead_code)]

pub mod fakes;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use session_store::{
    adapters::{
        in_memory::records::InMemoryRecordStore, postgres::PostgresRecordStore, qdrant::QdrantIndex,
    },
    auth::ports::SessionLocator,
    domain::EmbedderType,
    ports::{RecordStore, VectorIndex},
};
use sqlx::{Connection, PgConnection};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
};
use url::Url;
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

/// The address of the test Qdrant, once it answers. `None` if there is none.
pub async fn qdrant_url() -> Option<Url> {
    let url = std::env::var("SESSION_STORE_TEST_QDRANT_URL").ok()?;
    let url = Url::parse(&url).unwrap();
    let index = qdrant(&url, "");
    for _ in 0..60 {
        if index.check().await.is_ok() {
            return Some(url);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("no Qdrant at SESSION_STORE_TEST_QDRANT_URL");
}

pub fn qdrant(url: &Url, prefix: &str) -> QdrantIndex {
    QdrantIndex::with_prefix(url, EmbedderType::default().spec(), prefix).unwrap()
}

/// Connections to a server that a test can cut.
pub struct Proxy {
    pub addr: SocketAddr,
    target: String,
    connections: Option<tokio::task::JoinHandle<()>>,
}

impl Proxy {
    pub async fn new(target: String) -> Self {
        let addr = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr();
        let mut proxy = Self {
            addr: addr.unwrap(),
            target,
            connections: None,
        };
        proxy.start().await;
        proxy
    }

    pub async fn start(&mut self) {
        let listener = TcpListener::bind(self.addr).await.unwrap();
        let target = self.target.clone();
        self.connections = Some(tokio::spawn(async move {
            // Dropped with this task, which cuts them.
            let mut open = JoinSet::new();
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                let target = target.clone();
                open.spawn(async move {
                    let mut server = TcpStream::connect(target).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                });
            }
        }));
    }

    pub async fn stop(&mut self) {
        let connections = self.connections.take().unwrap();
        connections.abort();
        let _ = connections.await;
    }
}
