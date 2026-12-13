//! The writes: [`RecordTx`] over one database transaction.

use async_trait::async_trait;
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::OwnedMutexGuard;
use uuid::Uuid;

use super::{
    Result,
    error::store_error,
    keywords::{self, IndexedChunk},
    outbox,
    read::{SessionRow, kind_name},
};
use crate::{
    domain::{Chunk, StateTransition},
    ports::{ChangeKind, ProjectRecord, Queued, RecordTx, SessionRecord, TurnHead, TurnRecord},
};

/// Dropped without a commit, it rolls back.
pub(super) struct Tx {
    tx: Transaction<'static, Postgres>,
    org_id: Uuid,
    /// Before this transaction. Its row stays locked until the end.
    revision: i64,
    queued: Queued,
    /// Held until the end.
    _turn: OwnedMutexGuard<()>,
}

impl Tx {
    pub(super) async fn begin(
        pool: &PgPool,
        org_id: Uuid,
        turn: OwnedMutexGuard<()>,
    ) -> Result<Self> {
        let mut tx = pool.begin().await.map_err(store_error)?;
        // Updates nothing, but locks the row, whether it is new or not.
        let revision = sqlx::query_scalar!(
            "INSERT INTO org_revision AS r (org_id, revision) VALUES ($1, 0)
             ON CONFLICT (org_id) DO UPDATE SET revision = r.revision
             RETURNING revision",
            org_id,
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(store_error)?;
        Ok(Self {
            tx,
            org_id,
            revision,
            queued: Queued::default(),
            _turn: turn,
        })
    }

    /// Queues changes for the vector index, as part of this transaction.
    async fn queue(&mut self, kind: ChangeKind, ids: &[Uuid]) -> Result<()> {
        let queued = outbox::queue(&mut self.tx, self.org_id, kind, ids).await?;
        self.queued.add(kind, queued);
        Ok(())
    }
}

#[async_trait]
impl RecordTx for Tx {
    async fn revision(&mut self) -> Result<u64> {
        Ok(self.revision as u64)
    }

    async fn project(&mut self, id: Uuid) -> Result<Option<ProjectRecord>> {
        sqlx::query_as!(
            ProjectRecord,
            "SELECT id, local_id, name, updated_at FROM project WHERE org_id = $1 AND id = $2",
            self.org_id,
            id,
        )
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(store_error)
    }

    async fn project_by_local_id(&mut self, local: Option<Uuid>) -> Result<Option<ProjectRecord>> {
        sqlx::query_as!(
            ProjectRecord,
            "SELECT id, local_id, name, updated_at FROM project
             WHERE org_id = $1 AND local_id IS NOT DISTINCT FROM $2",
            self.org_id,
            local,
        )
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(store_error)
    }

    async fn put_project(&mut self, project: ProjectRecord) -> Result<()> {
        sqlx::query!(
            "INSERT INTO project (org_id, id, local_id, name, updated_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (org_id, id) DO UPDATE SET
                 local_id = excluded.local_id, name = excluded.name,
                 updated_at = excluded.updated_at",
            self.org_id,
            project.id,
            project.local_id,
            project.name,
            project.updated_at,
        )
        .execute(&mut *self.tx)
        .await
        .map_err(store_error)?;
        Ok(())
    }

    async fn delete_project(&mut self, id: Uuid) -> Result<()> {
        // By session: points of one that just moved still name its old project.
        let sessions = sqlx::query_scalar!(
            "SELECT id FROM session WHERE org_id = $1 AND project_id = $2",
            self.org_id,
            id,
        )
        .fetch_all(&mut *self.tx)
        .await
        .map_err(store_error)?;
        self.queue(ChangeKind::SessionPurge, &sessions).await?;
        sqlx::query!(
            "DELETE FROM project WHERE org_id = $1 AND id = $2",
            self.org_id,
            id,
        )
        .execute(&mut *self.tx)
        .await
        .map_err(store_error)?;
        Ok(())
    }

    async fn session(&mut self, id: Uuid) -> Result<Option<SessionRecord>> {
        let row = sqlx::query_as!(
            SessionRow,
            "SELECT * FROM session WHERE org_id = $1 AND id = $2",
            self.org_id,
            id,
        )
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(store_error)?;
        row.map(SessionRecord::try_from).transpose()
    }

    async fn put_session(&mut self, session: SessionRecord) -> Result<()> {
        let payload = &session.payload;
        let old = self.session(session.id()).await?.map(|old| old.payload);
        sqlx::query!(
            "INSERT INTO session
                 (org_id, id, project_id, name, status, status_since, executor, active_subagent,
                  stream_epoch, stream_seq, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
             ON CONFLICT (org_id, id) DO UPDATE SET
                 project_id = excluded.project_id, name = excluded.name,
                 status = excluded.status, status_since = excluded.status_since,
                 executor = excluded.executor, active_subagent = excluded.active_subagent,
                 stream_epoch = excluded.stream_epoch, stream_seq = excluded.stream_seq,
                 created_at = excluded.created_at, updated_at = excluded.updated_at",
            self.org_id,
            session.id(),
            payload.project_id,
            session.name,
            payload.status.as_str(),
            payload.status_since,
            payload.executor,
            payload.active_subagent,
            session.position.map(|p| p.epoch),
            // Ingest refuses larger ones.
            session.position.map(|p| p.seq as i64),
            session.created_at,
            session.updated_at,
        )
        .execute(&mut *self.tx)
        .await
        .map_err(store_error)?;
        // A new session has no points yet.
        if old.as_ref().is_some_and(|old| old != payload) {
            self.queue(ChangeKind::SessionState, &[session.id()])
                .await?;
        }
        if old.is_some_and(|old| old.project_id != payload.project_id) {
            sqlx::query!(
                "UPDATE chunk_keyword m SET project_id = $3
                 FROM turn t JOIN chunk c ON c.org_id = t.org_id AND c.turn_id = t.id
                 WHERE t.org_id = $1 AND t.session_id = $2
                     AND m.org_id = $1 AND m.chunk_id = c.id",
                self.org_id,
                session.id(),
                payload.project_id,
            )
            .execute(&mut *self.tx)
            .await
            .map_err(store_error)?;
        }
        Ok(())
    }

    async fn delete_session(&mut self, id: Uuid) -> Result<()> {
        self.queue(ChangeKind::SessionPurge, &[id]).await?;
        sqlx::query!(
            "DELETE FROM session WHERE org_id = $1 AND id = $2",
            self.org_id,
            id,
        )
        .execute(&mut *self.tx)
        .await
        .map_err(store_error)?;
        Ok(())
    }

    async fn evicted(&mut self, _: Uuid) -> Result<bool> {
        Ok(false)
    }

    async fn forget_evicted(&mut self, _: Uuid) -> Result<()> {
        Ok(())
    }

    async fn append_transition(&mut self, session_id: Uuid, t: StateTransition) -> Result<()> {
        sqlx::query!(
            r#"INSERT INTO state_transition (org_id, session_id, "from", "to", at, kind)
               VALUES ($1, $2, $3, $4, $5, $6)"#,
            self.org_id,
            session_id,
            t.from.map(|s| s.as_str()),
            t.to.as_str(),
            t.at,
            kind_name(t.kind),
        )
        .execute(&mut *self.tx)
        .await
        .map_err(store_error)?;
        Ok(())
    }

    async fn turn(&mut self, id: Uuid) -> Result<Option<TurnHead>> {
        sqlx::query_as!(
            TurnHead,
            "SELECT session_id, content_hash, updated_at FROM turn WHERE org_id = $1 AND id = $2",
            self.org_id,
            id,
        )
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(store_error)
    }

    async fn put_turn(&mut self, mut turn: TurnRecord) -> Result<()> {
        let project_id = sqlx::query_scalar!(
            "SELECT project_id FROM session WHERE org_id = $1 AND id = $2",
            self.org_id,
            turn.head.session_id,
        )
        .fetch_one(&mut *self.tx)
        .await
        .map_err(store_error)?;
        sqlx::query!(
            "INSERT INTO turn
                 (org_id, id, session_id, content_hash, prompt_len, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (org_id, id) DO UPDATE SET
                 content_hash = excluded.content_hash, prompt_len = excluded.prompt_len,
                 created_at = excluded.created_at, updated_at = excluded.updated_at",
            self.org_id,
            turn.id,
            turn.head.session_id,
            turn.head.content_hash,
            turn.prompt_len().map(|len| len as i32),
            turn.created_at,
            turn.head.updated_at,
        )
        .execute(&mut *self.tx)
        .await
        .map_err(store_error)?;
        let old = sqlx::query!(
            "SELECT id, text FROM chunk WHERE org_id = $1 AND turn_id = $2 ORDER BY part",
            self.org_id,
            turn.id,
        )
        .fetch_all(&mut *self.tx)
        .await
        .map_err(store_error)?;
        turn.keep_chunk_ids(old.iter().map(|c| c.id));
        let is_new =
            |(i, chunk): &(usize, &Chunk)| old.get(*i).is_none_or(|c| c.text != chunk.text);
        let new = turn.chunks().iter().enumerate().filter(is_new);
        let new: Vec<Uuid> = new.map(|(_, chunk)| chunk.id).collect();
        self.queue(ChangeKind::ChunkUpsert, &new).await?;
        let gone = old.iter().skip(turn.chunks().len());
        let gone: Vec<Uuid> = gone.map(|c| c.id).collect();
        self.queue(ChangeKind::ChunkDelete, &gone).await?;
        // Their keywords go with them.
        sqlx::query!(
            "DELETE FROM chunk WHERE org_id = $1 AND turn_id = $2",
            self.org_id,
            turn.id,
        )
        .execute(&mut *self.tx)
        .await
        .map_err(store_error)?;

        let chunks = turn.chunks();
        let ids: Vec<Uuid> = chunks.iter().map(|c| c.id).collect();
        let parts: Vec<i32> = chunks.iter().map(|c| c.part as i32).collect();
        let texts: Vec<String> = chunks.iter().map(|c| c.text.clone()).collect();
        sqlx::query!(
            "INSERT INTO chunk (org_id, id, turn_id, part, text)
             SELECT $1, c.id, $2, c.part, c.text
             FROM unnest($3::uuid[], $4::int[], $5::text[]) AS c (id, part, text)",
            self.org_id,
            turn.id,
            &ids,
            &parts,
            &texts,
        )
        .execute(&mut *self.tx)
        .await
        .map_err(store_error)?;
        let keywords = turn.keywords().into_iter();
        let keywords = keywords.map(|(chunk, mentions)| IndexedChunk {
            org_id: self.org_id,
            project_id,
            id: chunk.id,
            mentions,
        });
        keywords::insert(&mut self.tx, keywords).await
    }

    fn queued(&self) -> Queued {
        self.queued
    }

    async fn commit(mut self: Box<Self>) -> Result<u64> {
        let revision = sqlx::query_scalar!(
            "UPDATE org_revision SET revision = revision + 1 WHERE org_id = $1 RETURNING revision",
            self.org_id,
        )
        .fetch_one(&mut *self.tx)
        .await
        .map_err(store_error)?;
        self.tx.commit().await.map_err(store_error)?;
        Ok(revision as u64)
    }
}
