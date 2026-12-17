//! The reads: [`RecordStore`] and [`SessionLocator`].

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    PostgresRecordStore, Result,
    error::{corrupt, store_error},
    keywords::key_id,
    tx,
};
use crate::{
    auth::{
        ProjectScope,
        ports::{SessionLocator, StoreError},
    },
    domain::{Chunk, Payload, SessionStatus, StateTransition, TransitionKind},
    ports::{
        ChunkLocation, ChunkMention, KeywordHit, KeywordLookup, ProjectRecord, RecordStore,
        RecordStoreError, RecordTx, SessionFilter, SessionRecord, SessionView, StoreStats,
        StreamPosition, TurnHead, TurnRecord,
    },
};

/// A row of `session`.
pub(super) struct SessionRow {
    pub org_id: Uuid,
    pub id: Uuid,
    pub project_id: Uuid,
    pub name: Option<String>,
    pub status: String,
    pub status_since: DateTime<Utc>,
    pub executor: String,
    pub active_subagent: Option<String>,
    pub stream_epoch: Option<Uuid>,
    pub stream_seq: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl TryFrom<SessionRow> for SessionRecord {
    type Error = RecordStoreError;

    fn try_from(row: SessionRow) -> Result<Self> {
        let position = match (row.stream_epoch, row.stream_seq) {
            (Some(epoch), Some(seq)) => Some(StreamPosition {
                epoch,
                seq: seq.try_into().map_err(|_| corrupt("stream_seq"))?,
            }),
            _ => None,
        };
        Ok(Self {
            payload: Payload::chunk(
                row.org_id,
                row.id,
                row.project_id,
                status(&row.status)?,
                row.executor,
                row.active_subagent,
                row.status_since,
            ),
            name: row.name,
            position,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

fn status(name: &str) -> Result<SessionStatus> {
    let mut all = SessionStatus::ALL.into_iter();
    all.find(|s| s.as_str() == name)
        .ok_or_else(|| corrupt("status"))
}

pub(super) fn kind_name(kind: TransitionKind) -> &'static str {
    match kind {
        TransitionKind::Normal => "normal",
        TransitionKind::Resync => "resync",
    }
}

fn kind(name: &str) -> Result<TransitionKind> {
    [TransitionKind::Normal, TransitionKind::Resync]
        .into_iter()
        .find(|k| kind_name(*k) == name)
        .ok_or_else(|| corrupt("transition kind"))
}

/// The project ids to keep to. `None` for no limit.
fn project_ids(scope: &ProjectScope) -> Option<Vec<Uuid>> {
    match scope {
        ProjectScope::All => None,
        ProjectScope::Only(ids) => Some(ids.iter().copied().collect()),
    }
}

/// The sessions in the scope of `filter` that its retention policy drops.
async fn hidden(
    conn: &mut PgConnection,
    org_id: Uuid,
    filter: &SessionFilter,
    projects: Option<&[Uuid]>,
) -> Result<Vec<Uuid>> {
    if filter.retention.keeps_all() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as!(
        SessionRow,
        "SELECT * FROM session
         WHERE org_id = $1 AND ($2::uuid[] IS NULL OR project_id = ANY($2))",
        org_id,
        projects as Option<&[Uuid]>,
    )
    .fetch_all(conn)
    .await
    .map_err(store_error)?;
    let mut hidden = Vec::new();
    for row in rows {
        let session = SessionRecord::try_from(row)?;
        if !filter.admits(&session) {
            hidden.push(session.id());
        }
    }
    Ok(hidden)
}

/// Adds to each record what hangs off it. `conn` must be on one snapshot.
async fn views(
    conn: &mut PgConnection,
    org_id: Uuid,
    records: Vec<SessionRecord>,
) -> Result<Vec<SessionView>> {
    if records.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<Uuid> = records.iter().map(SessionRecord::id).collect();

    let rows = sqlx::query!(
        r#"SELECT session_id, "from", "to", at, kind FROM state_transition
           WHERE org_id = $1 AND session_id = ANY($2) ORDER BY id"#,
        org_id,
        &ids,
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(store_error)?;
    let mut transitions: HashMap<Uuid, Vec<StateTransition>> = HashMap::new();
    for row in rows {
        let session = transitions.entry(row.session_id).or_default();
        session.push(StateTransition {
            from: row.from.as_deref().map(status).transpose()?,
            to: status(&row.to)?,
            at: row.at,
            kind: kind(&row.kind)?,
        });
    }

    let rows = sqlx::query!(
        "SELECT c.turn_id, c.id, c.part, c.text FROM turn t
         JOIN chunk c ON c.org_id = t.org_id AND c.turn_id = t.id
         WHERE t.org_id = $1 AND t.session_id = ANY($2) ORDER BY c.turn_id, c.part",
        org_id,
        &ids,
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(store_error)?;
    let mut chunks: HashMap<Uuid, Vec<Chunk>> = HashMap::new();
    for row in rows {
        chunks.entry(row.turn_id).or_default().push(Chunk {
            id: row.id,
            turn_id: row.turn_id,
            part: row.part as u32,
            text: row.text,
        });
    }

    let rows = sqlx::query!(
        "SELECT * FROM turn WHERE org_id = $1 AND session_id = ANY($2)",
        org_id,
        &ids,
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(store_error)?;
    let mut turns: HashMap<Uuid, BTreeMap<Uuid, Arc<TurnRecord>>> = HashMap::new();
    for row in rows {
        let head = TurnHead {
            session_id: row.session_id,
            content_hash: row.content_hash,
            updated_at: row.updated_at,
        };
        let chunks = chunks.remove(&row.id).unwrap_or_default();
        let prompt_len = row.prompt_len.map(|len| len as usize);
        let turn = TurnRecord::from_stored(row.id, head, row.created_at, chunks, prompt_len);
        let session = turns.entry(row.session_id).or_default();
        session.insert(row.id, Arc::new(turn));
    }

    let views = records.into_iter().map(|record| SessionView {
        transitions: transitions.remove(&record.id()).unwrap_or_default(),
        turns: turns.remove(&record.id()).unwrap_or_default(),
        record,
    });
    Ok(views.collect())
}

#[async_trait]
impl RecordStore for PostgresRecordStore {
    async fn begin(&self, org_id: Uuid) -> Result<Box<dyn RecordTx>> {
        let turn = self.turn(org_id).await?;
        Ok(Box::new(tx::Tx::begin(&self.pool, org_id, turn).await?))
    }

    async fn check(&self) -> Result<()> {
        sqlx::query!("SELECT instance_id FROM store_meta")
            .fetch_one(&self.pool)
            .await
            .map_err(store_error)?;
        Ok(())
    }

    async fn session(&self, org_id: Uuid, session_id: Uuid) -> Result<Option<Arc<SessionView>>> {
        let mut snapshot = self.snapshot().await?;
        let row = sqlx::query_as!(
            SessionRow,
            "SELECT * FROM session WHERE org_id = $1 AND id = $2",
            org_id,
            session_id,
        )
        .fetch_optional(&mut *snapshot)
        .await
        .map_err(store_error)?;
        let records = row.map(SessionRecord::try_from).transpose()?;
        let views = views(&mut snapshot, org_id, Vec::from_iter(records)).await?;
        Ok(views.into_iter().next().map(Arc::new))
    }

    async fn sessions(
        &self,
        org_id: Uuid,
        ids: &[Uuid],
        filter: &SessionFilter,
    ) -> Result<HashMap<Uuid, Arc<SessionView>>> {
        let mut snapshot = self.snapshot().await?;
        let rows = sqlx::query_as!(
            SessionRow,
            "SELECT * FROM session WHERE org_id = $1 AND id = ANY($2)",
            org_id,
            ids,
        )
        .fetch_all(&mut *snapshot)
        .await
        .map_err(store_error)?;
        let records = rows.into_iter().map(SessionRecord::try_from);
        let mut records = records.collect::<Result<Vec<_>>>()?;
        records.retain(|s| filter.admits(s));
        let views = views(&mut snapshot, org_id, records).await?;
        let views = views.into_iter().map(|s| (s.record.id(), Arc::new(s)));
        Ok(views.collect())
    }

    async fn project(&self, org_id: Uuid, project_id: Uuid) -> Result<Option<ProjectRecord>> {
        sqlx::query_as!(
            ProjectRecord,
            "SELECT id, local_id, name, updated_at FROM project WHERE org_id = $1 AND id = $2",
            org_id,
            project_id,
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(store_error)
    }

    async fn list_sessions(
        &self,
        org_id: Uuid,
        filter: &SessionFilter,
        status: Option<&[SessionStatus]>,
        after: Option<(DateTime<Utc>, Uuid)>,
        limit: usize,
    ) -> Result<Vec<Arc<SessionView>>> {
        let projects = project_ids(&filter.projects);
        let status: Option<Vec<String>> =
            status.map(|wanted| wanted.iter().map(|s| s.as_str().to_owned()).collect());
        let mut snapshot = self.snapshot().await?;
        let hidden = hidden(&mut snapshot, org_id, filter, projects.as_deref()).await?;
        let rows = sqlx::query_as!(
            SessionRow,
            "SELECT * FROM session
             WHERE org_id = $1 AND ($2::uuid[] IS NULL OR project_id = ANY($2))
                 AND id <> ALL($3) AND ($4::text[] IS NULL OR status = ANY($4))
                 AND ($5::timestamptz IS NULL
                     OR status_since < $5 OR (status_since = $5 AND id > $6))
             ORDER BY status_since DESC, id LIMIT $7",
            org_id,
            projects.as_deref() as Option<&[Uuid]>,
            &hidden,
            status.as_deref() as Option<&[String]>,
            after.map(|(since, _)| since),
            after.map(|(_, id)| id),
            i64::try_from(limit).unwrap_or(i64::MAX),
        )
        .fetch_all(&mut *snapshot)
        .await
        .map_err(store_error)?;
        let records = rows.into_iter().map(SessionRecord::try_from);
        let records = records.collect::<Result<Vec<_>>>()?;
        let views = views(&mut snapshot, org_id, records).await?;
        Ok(views.into_iter().map(Arc::new).collect())
    }

    async fn lookup_keywords(
        &self,
        org_id: Uuid,
        keys: &[String],
        filter: &SessionFilter,
        max_chunks: Option<usize>,
    ) -> Result<KeywordLookup> {
        let key_ids: Vec<Uuid> = keys.iter().map(|key| key_id(key)).collect();
        let projects = project_ids(&filter.projects);
        let mut snapshot = self.snapshot().await?;
        let revision = revision(&mut snapshot, org_id).await?;
        let hidden = hidden(&mut snapshot, org_id, filter, projects.as_deref()).await?;

        // Per key, with a limit of one mention too many. Where each chunk is
        // comes after that, once per chunk instead of once per mention.
        let found = sqlx::query!(
            r#"SELECT k.nr AS "nr!", v.chunks AS "chunks!", v.counts AS "counts!"
               FROM unnest($2::uuid[]) WITH ORDINALITY AS k (key_id, nr)
               CROSS JOIN LATERAL (
                   SELECT array_agg(l.chunk_id) AS chunks, array_agg(l.count) AS counts
                   FROM (
                       SELECT m.chunk_id, m.count FROM chunk_keyword m
                       WHERE m.org_id = $1 AND m.key_id = k.key_id
                           AND ($3::uuid[] IS NULL OR m.project_id = ANY($3))
                           AND (cardinality($4::uuid[]) = 0 OR m.chunk_id NOT IN (
                               SELECT c.id FROM turn t
                               JOIN chunk c ON c.org_id = $1 AND c.turn_id = t.id
                               WHERE t.org_id = $1 AND t.session_id = ANY($4)
                           ))
                       LIMIT $5::bigint + 1
                   ) l
               ) v
               WHERE cardinality(v.chunks) > 0
                   AND ($5 IS NULL OR cardinality(v.chunks) <= $5)
               ORDER BY k.nr"#,
            org_id,
            &key_ids,
            projects.as_deref() as Option<&[Uuid]>,
            &hidden,
            max_chunks.map(|max| i64::try_from(max).unwrap_or(i64::MAX - 1)),
        )
        .fetch_all(&mut *snapshot)
        .await
        .map_err(store_error)?;

        let chunks: HashSet<Uuid> = found.iter().flat_map(|k| &k.chunks).copied().collect();
        let rows = sqlx::query!(
            "SELECT c.id, c.turn_id, c.part, t.session_id FROM chunk c
             JOIN turn t ON t.org_id = c.org_id AND t.id = c.turn_id
             WHERE c.org_id = $1 AND c.id = ANY($2)",
            org_id,
            &Vec::from_iter(chunks),
        )
        .fetch_all(&mut *snapshot)
        .await
        .map_err(store_error)?;
        let sessions: HashSet<Uuid> = rows.iter().map(|r| r.session_id).collect();
        let places: HashMap<Uuid, _> = rows.into_iter().map(|r| (r.id, r)).collect();
        let keywords = found.into_iter().map(|k| KeywordHit {
            key: keys[k.nr as usize - 1].clone(),
            chunks: (k.chunks.iter().zip(k.counts))
                .filter_map(|(id, count)| {
                    let place = places.get(id)?;
                    Some(ChunkMention {
                        session_id: place.session_id,
                        turn_id: place.turn_id,
                        part: place.part as u32,
                        count: count as u32,
                    })
                })
                .collect(),
        });
        let keywords = keywords.collect();

        let rows = sqlx::query!(
            "SELECT id, status FROM session WHERE org_id = $1 AND id = ANY($2)",
            org_id,
            &Vec::from_iter(sessions),
        )
        .fetch_all(&mut *snapshot)
        .await
        .map_err(store_error)?;
        let sessions = rows.iter().map(|r| Ok((r.id, status(&r.status)?)));
        Ok(KeywordLookup {
            revision,
            keywords,
            sessions: sessions.collect::<Result<_>>()?,
        })
    }

    async fn locate_chunks(
        &self,
        org_id: Uuid,
        ids: &[Uuid],
        filter: &SessionFilter,
        status: Option<&[SessionStatus]>,
    ) -> Result<Vec<ChunkLocation>> {
        let mut snapshot = self.snapshot().await?;
        let places = sqlx::query!(
            "SELECT c.id, c.turn_id, c.part, t.session_id FROM chunk c
             JOIN turn t ON t.org_id = c.org_id AND t.id = c.turn_id
             WHERE c.org_id = $1 AND c.id = ANY($2)",
            org_id,
            ids,
        )
        .fetch_all(&mut *snapshot)
        .await
        .map_err(store_error)?;
        let sessions: HashSet<Uuid> = places.iter().map(|p| p.session_id).collect();
        let rows = sqlx::query_as!(
            SessionRow,
            "SELECT * FROM session WHERE org_id = $1 AND id = ANY($2)",
            org_id,
            &Vec::from_iter(sessions),
        )
        .fetch_all(&mut *snapshot)
        .await
        .map_err(store_error)?;
        let mut admitted = HashSet::new();
        for row in rows {
            let session = SessionRecord::try_from(row)?;
            let live = session.payload.status;
            if filter.admits(&session) && status.is_none_or(|wanted| wanted.contains(&live)) {
                admitted.insert(session.id());
            }
        }
        let places = places.into_iter();
        let places = places.filter(|p| admitted.contains(&p.session_id));
        Ok(places
            .map(|p| ChunkLocation {
                chunk_id: p.id,
                session_id: p.session_id,
                turn_id: p.turn_id,
                part: p.part as u32,
            })
            .collect())
    }

    async fn aliases(&self, org_id: Uuid, key: &str) -> Result<Vec<String>> {
        let mut aliases = sqlx::query_scalar!(
            r#"SELECT DISTINCT alias AS "alias!" FROM chunk_keyword, unnest(aliases) AS alias
               WHERE org_id = $1 AND key_id = $2"#,
            org_id,
            key_id(key),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(store_error)?;
        // Not in SQL, where the order depends on the database's locale.
        aliases.sort_unstable();
        Ok(aliases)
    }

    async fn revision(&self, org_id: Uuid) -> Result<u64> {
        let mut conn = self.pool.acquire().await.map_err(store_error)?;
        revision(&mut conn, org_id).await
    }

    async fn visible_chunks(&self, org_id: Uuid, filter: &SessionFilter) -> Result<u64> {
        let projects = project_ids(&filter.projects);
        let mut snapshot = self.snapshot().await?;
        let hidden = hidden(&mut snapshot, org_id, filter, projects.as_deref()).await?;
        // Not checked at build time: the query cache holds no new queries yet.
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM chunk c
             JOIN turn t ON t.org_id = c.org_id AND t.id = c.turn_id
             JOIN session s ON s.org_id = t.org_id AND s.id = t.session_id
             WHERE c.org_id = $1
                 AND ($2::uuid[] IS NULL OR s.project_id = ANY($2))
                 AND NOT (s.id = ANY($3))",
        )
        .bind(org_id)
        .bind(projects.as_deref())
        .bind(&hidden)
        .fetch_one(&mut *snapshot)
        .await
        .map_err(store_error)?;
        Ok(count as u64)
    }

    async fn memory_bytes(&self) -> Result<Option<u64>> {
        Ok(None)
    }

    async fn stats(&self) -> Result<StoreStats> {
        let sessions = sqlx::query_scalar!(r#"SELECT count(*) AS "count!" FROM session"#)
            .fetch_one(&self.pool)
            .await
            .map_err(store_error)?;
        Ok(StoreStats {
            sessions: sessions as u64,
            ..StoreStats::default()
        })
    }
}

async fn revision(conn: &mut PgConnection, org_id: Uuid) -> Result<u64> {
    let revision = sqlx::query_scalar!(
        "SELECT revision FROM org_revision WHERE org_id = $1",
        org_id
    )
    .fetch_optional(conn)
    .await
    .map_err(store_error)?;
    Ok(revision.unwrap_or(0) as u64)
}

fn locator_error(err: sqlx::Error) -> StoreError {
    match store_error(err) {
        RecordStoreError::Unavailable(source) => {
            tracing::warn!(error = %source, "record store unavailable");
            StoreError::Unavailable
        }
        RecordStoreError::Other(source) => StoreError::Other(source),
        err @ RecordStoreError::Full => StoreError::Other(err.into()),
    }
}

#[async_trait]
impl SessionLocator for PostgresRecordStore {
    async fn current_project(
        &self,
        org_id: Uuid,
        session_id: Uuid,
    ) -> std::result::Result<Option<Uuid>, StoreError> {
        sqlx::query_scalar!(
            "SELECT project_id FROM session WHERE org_id = $1 AND id = $2",
            org_id,
            session_id,
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(locator_error)
    }

    async fn projects_exist(
        &self,
        org_id: Uuid,
        ids: &[Uuid],
    ) -> std::result::Result<bool, StoreError> {
        sqlx::query_scalar!(
            r#"SELECT NOT EXISTS (
                   SELECT 1 FROM unnest($2::uuid[]) AS wanted (id)
                   WHERE NOT EXISTS (SELECT 1 FROM project p WHERE p.org_id = $1 AND p.id = wanted.id)
               ) AS "all!""#,
            org_id,
            ids,
        )
        .fetch_one(&self.pool)
        .await
        .map_err(locator_error)
    }
}
