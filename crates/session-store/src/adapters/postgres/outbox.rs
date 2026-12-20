//! The table `outbox`: writing it as part of a batch, and reading it for the
//! indexer ([`IndexFeed`]).

use std::time::Duration;

use async_trait::async_trait;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    PostgresRecordStore, Result,
    error::{corrupt, store_error},
    read::SessionRow,
};
use crate::{
    domain::Payload,
    ports::{
        Backlog, Change, ChangeKind, ChunkKey, IndexChunk, IndexFeed, IndexLease, SessionRecord,
    },
};

/// Queues one change for each of `ids`. Returns how many.
pub(super) async fn queue(
    conn: &mut PgConnection,
    org_id: Uuid,
    kind: ChangeKind,
    ids: &[Uuid],
) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    let queued = sqlx::query!(
        "INSERT INTO outbox (org_id, kind, entity_id)
         SELECT $1, $2, id FROM unnest($3::uuid[]) AS id
         ON CONFLICT (org_id, kind, entity_id) DO UPDATE SET
             seq = excluded.seq, attempts = 0, next_attempt_at = excluded.next_attempt_at",
        org_id,
        kind.as_str(),
        ids,
    )
    .execute(conn)
    .await
    .map_err(store_error)?;
    Ok(queued.rows_affected())
}

/// Queues the payload of every session.
pub(super) async fn queue_all_sessions(conn: &mut PgConnection) -> Result<()> {
    sqlx::query!(
        "INSERT INTO outbox (org_id, kind, entity_id) SELECT org_id, $1, id FROM session
         ON CONFLICT (org_id, kind, entity_id) DO UPDATE SET
             seq = excluded.seq, attempts = 0, next_attempt_at = excluded.next_attempt_at",
        ChangeKind::SessionState.as_str(),
    )
    .execute(conn)
    .await
    .map_err(store_error)?;
    Ok(())
}

#[async_trait]
impl IndexFeed for PostgresRecordStore {
    async fn lease(&self) -> Result<Option<Box<dyn IndexLease>>> {
        let mut conn = self.pool.acquire().await.map_err(store_error)?;
        // Of the schema, since the lock itself is one for the whole database.
        let locked = sqlx::query_scalar!(
            r#"SELECT pg_try_advisory_lock(
                   hashtextextended('session-store indexer ' || current_schema(), 0)) AS "locked!""#,
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(store_error)?;
        // Out of the pool: the lock ends with the connection.
        Ok(locked.then(|| Box::new(Lease(conn.detach())) as Box<dyn IndexLease>))
    }

    async fn backlog(&self) -> Result<Backlog> {
        let row = sqlx::query!(
            r#"SELECT count(*) AS "waiting!",
                   coalesce(extract(epoch FROM now() - min(created_at)), 0)::float8 AS "oldest!"
               FROM outbox"#,
        )
        .fetch_one(&self.pool)
        .await
        .map_err(store_error)?;
        Ok(Backlog {
            waiting: row.waiting as u64,
            oldest: Duration::from_secs_f64(row.oldest.max(0.0)),
        })
    }

    async fn has_changes(&self, org_id: Uuid) -> Result<bool> {
        sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM outbox WHERE org_id = $1) AS "waits!""#,
            org_id,
        )
        .fetch_one(&self.pool)
        .await
        .map_err(store_error)
    }

    async fn active_collection(&self) -> Result<Option<String>> {
        // The text of `Lease::collection`, so that it needs no other prepared query.
        let found = sqlx::query_scalar!(
            "SELECT index_collection FROM store_meta WHERE index_instance_id = instance_id",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(store_error)?;
        Ok(found.flatten())
    }
}

/// The connection that has the lock. Every statement runs on it, so none runs
/// without the lock.
struct Lease(PgConnection);

struct ChangeRow {
    org_id: Uuid,
    kind: String,
    entity_id: Uuid,
    seq: i64,
    attempts: i32,
}

impl TryFrom<ChangeRow> for Change {
    type Error = crate::ports::RecordStoreError;

    fn try_from(row: ChangeRow) -> Result<Self> {
        let mut kinds = ChangeKind::ALL.into_iter();
        let kind = kinds.find(|k| k.as_str() == row.kind);
        Ok(Self {
            org_id: row.org_id,
            kind: kind.ok_or_else(|| corrupt("outbox kind"))?,
            id: row.entity_id,
            seq: row.seq,
            attempts: row.attempts as u32,
        })
    }
}

#[async_trait]
impl IndexLease for Lease {
    async fn collection(&mut self) -> Result<Option<String>> {
        let found = sqlx::query_scalar!(
            "SELECT index_collection FROM store_meta WHERE index_instance_id = instance_id",
        )
        .fetch_optional(&mut self.0)
        .await
        .map_err(store_error)?;
        Ok(found.flatten())
    }

    async fn start_build(&mut self, collection: &str) -> Result<()> {
        // One statement, so one transaction. It waits for a batch that holds a
        // row, so each row it removes is of a batch that can be read now.
        sqlx::query!(
            "WITH gone AS (DELETE FROM outbox)
             UPDATE store_meta SET index_collection = $1, index_instance_id = instance_id",
            collection,
        )
        .execute(&mut self.0)
        .await
        .map_err(store_error)?;
        Ok(())
    }

    async fn chunk_count(&mut self) -> Result<u64> {
        let count = sqlx::query_scalar!(r#"SELECT count(*) AS "count!" FROM chunk"#)
            .fetch_one(&mut self.0)
            .await
            .map_err(store_error)?;
        Ok(count as u64)
    }

    async fn waiting_chunks(&mut self) -> Result<u64> {
        let count = sqlx::query_scalar!(
            r#"SELECT count(*) AS "count!" FROM outbox WHERE kind = $1"#,
            ChangeKind::ChunkUpsert.as_str(),
        )
        .fetch_one(&mut self.0)
        .await
        .map_err(store_error)?;
        Ok(count as u64)
    }

    async fn page(&mut self, last: ChunkKey, limit: u32) -> Result<Vec<ChunkKey>> {
        let rows = sqlx::query!(
            "SELECT org_id, id FROM chunk WHERE (org_id, id) > ($1, $2)
             ORDER BY org_id, id LIMIT $3",
            last.0,
            last.1,
            i64::from(limit),
        )
        .fetch_all(&mut self.0)
        .await
        .map_err(store_error)?;
        Ok(rows.into_iter().map(|r| (r.org_id, r.id)).collect())
    }

    async fn ready(&mut self, count: u32, wait: Duration) -> Result<bool> {
        sqlx::query_scalar!(
            r#"SELECT (SELECT count(*) FROM (SELECT 1 FROM outbox
                          WHERE next_attempt_at <= now() LIMIT $1) AS due) >= $1
                   OR EXISTS (SELECT 1 FROM outbox WHERE next_attempt_at <= now()
                          AND created_at <= now() - make_interval(secs => $2)) AS "ready!""#,
            i64::from(count),
            wait.as_secs_f64(),
        )
        .fetch_one(&mut self.0)
        .await
        .map_err(store_error)
    }

    async fn due(&mut self, limit: u32) -> Result<Vec<Change>> {
        let rows = sqlx::query_as!(
            ChangeRow,
            "SELECT org_id, kind, entity_id, seq, attempts FROM outbox
             WHERE kind <> $1 AND next_attempt_at <= now() ORDER BY seq LIMIT $2",
            ChangeKind::ChunkUpsert.as_str(),
            i64::from(limit),
        )
        .fetch_all(&mut self.0)
        .await
        .map_err(store_error)?;
        rows.into_iter().map(Change::try_from).collect()
    }

    async fn due_chunks(&mut self, limit: u32) -> Result<Vec<Change>> {
        let rows = sqlx::query_as!(
            ChangeRow,
            "SELECT org_id, kind, entity_id, seq, attempts FROM outbox o
             WHERE kind = $1 AND next_attempt_at <= now() AND NOT EXISTS (
                 SELECT 1 FROM chunk c
                 JOIN turn t ON t.org_id = c.org_id AND t.id = c.turn_id
                 JOIN outbox p ON p.org_id = t.org_id AND p.kind = $2
                     AND p.entity_id = t.session_id
                 WHERE c.org_id = o.org_id AND c.id = o.entity_id)
             ORDER BY seq LIMIT $3",
            ChangeKind::ChunkUpsert.as_str(),
            ChangeKind::SessionPurge.as_str(),
            i64::from(limit),
        )
        .fetch_all(&mut self.0)
        .await
        .map_err(store_error)?;
        rows.into_iter().map(Change::try_from).collect()
    }

    async fn session(&mut self, org_id: Uuid, id: Uuid) -> Result<Option<Payload>> {
        let row = sqlx::query_as!(
            SessionRow,
            "SELECT * FROM session WHERE org_id = $1 AND id = $2",
            org_id,
            id,
        )
        .fetch_optional(&mut self.0)
        .await
        .map_err(store_error)?;
        let session = row.map(SessionRecord::try_from).transpose()?;
        Ok(session.map(|s| s.payload))
    }

    async fn chunks(&mut self, keys: &[ChunkKey]) -> Result<Vec<IndexChunk>> {
        let (orgs, ids): (Vec<Uuid>, Vec<Uuid>) = keys.iter().copied().unzip();
        let rows = sqlx::query!(
            "SELECT c.id AS chunk_id, c.text, s.* FROM unnest($1::uuid[], $2::uuid[]) AS k (org_id, id)
             JOIN chunk c ON c.org_id = k.org_id AND c.id = k.id
             JOIN turn t ON t.org_id = c.org_id AND t.id = c.turn_id
             JOIN session s ON s.org_id = t.org_id AND s.id = t.session_id
             ORDER BY c.org_id, c.id",
            &orgs,
            &ids,
        )
        .fetch_all(&mut self.0)
        .await
        .map_err(store_error)?;
        let chunks = rows.into_iter().map(|row| {
            let session = SessionRecord::try_from(SessionRow {
                org_id: row.org_id,
                id: row.id,
                project_id: row.project_id,
                name: row.name,
                status: row.status,
                status_since: row.status_since,
                executor: row.executor,
                active_subagent: row.active_subagent,
                stream_epoch: row.stream_epoch,
                stream_seq: row.stream_seq,
                created_at: row.created_at,
                updated_at: row.updated_at,
            })?;
            Ok(IndexChunk {
                id: row.chunk_id,
                text: row.text,
                payload: session.payload,
            })
        });
        chunks.collect()
    }

    async fn done(&mut self, changes: &[Change]) -> Result<()> {
        let seqs: Vec<i64> = changes.iter().map(|c| c.seq).collect();
        sqlx::query!("DELETE FROM outbox WHERE seq = ANY($1)", &seqs)
            .execute(&mut self.0)
            .await
            .map_err(store_error)?;
        Ok(())
    }

    async fn postpone(&mut self, change: &Change, delay: Duration) -> Result<()> {
        sqlx::query!(
            "UPDATE outbox SET attempts = attempts + 1,
                 next_attempt_at = now() + make_interval(secs => $2)
             WHERE seq = $1",
            change.seq,
            delay.as_secs_f64(),
        )
        .execute(&mut self.0)
        .await
        .map_err(store_error)?;
        Ok(())
    }

    async fn queue_chunk(&mut self, key: ChunkKey, delay: Duration) -> Result<()> {
        // A row that is there already is of a newer text.
        sqlx::query!(
            "INSERT INTO outbox (org_id, kind, entity_id, attempts, next_attempt_at)
             VALUES ($1, $2, $3, 1, now() + make_interval(secs => $4))
             ON CONFLICT (org_id, kind, entity_id) DO NOTHING",
            key.0,
            ChangeKind::ChunkUpsert.as_str(),
            key.1,
            delay.as_secs_f64(),
        )
        .execute(&mut self.0)
        .await
        .map_err(store_error)?;
        Ok(())
    }
}
