//! Writing `chunk_keyword`, the lexical index derived from `chunk.text`.

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{Result, error::store_error, outbox};
use crate::domain::{Mention, NORMALIZER_VERSION, mentions};

/// Between the aliases of one mention. No word has a control character.
const ALIAS_SEPARATOR: &str = "\u{1f}";
/// How many chunks one transaction gets new keywords for.
const PAGE: i64 = 500;

/// What `chunk_keyword.key_id` holds for `key`.
pub(super) fn key_id(key: &str) -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, key.as_bytes())
}

/// A chunk and what `chunk_keyword` holds for it.
pub(super) struct IndexedChunk {
    pub org_id: Uuid,
    /// Of its session.
    pub project_id: Uuid,
    pub id: Uuid,
    pub mentions: Vec<Mention>,
}

/// Adds the mentions of chunks that have none yet.
pub(super) async fn insert(
    conn: &mut PgConnection,
    chunks: impl IntoIterator<Item = IndexedChunk>,
) -> Result<()> {
    let (mut orgs, mut projects) = (Vec::new(), Vec::new());
    let (mut ids, mut key_ids) = (Vec::new(), Vec::new());
    let (mut keys, mut aliases, mut counts) = (Vec::new(), Vec::new(), Vec::new());
    for chunk in chunks {
        for mention in chunk.mentions {
            orgs.push(chunk.org_id);
            projects.push(chunk.project_id);
            ids.push(chunk.id);
            key_ids.push(key_id(&mention.key));
            keys.push(mention.key);
            aliases.push(mention.aliases.join(ALIAS_SEPARATOR));
            counts.push(mention.count as i32);
        }
    }
    // `unnest` would flatten an array of arrays, so aliases come joined.
    sqlx::query!(
        "INSERT INTO chunk_keyword
             (org_id, project_id, chunk_id, key_id, key, aliases, count, normalizer_version)
         SELECT m.org_id, m.project_id, m.chunk_id, m.key_id, m.key,
             string_to_array(m.aliases, $8), m.count, $9
         FROM unnest($1::uuid[], $2::uuid[], $3::uuid[], $4::uuid[], $5::text[], $6::text[],
                 $7::int[])
             AS m (org_id, project_id, chunk_id, key_id, key, aliases, count)",
        &orgs,
        &projects,
        &ids,
        &key_ids,
        &keys,
        &aliases,
        &counts,
        ALIAS_SEPARATOR,
        NORMALIZER_VERSION as i32,
    )
    .execute(conn)
    .await
    .map_err(store_error)?;
    Ok(())
}

/// Derives all keywords again if another Normalizer made them. Safe to stop
/// half way: the next startup begins again. No other process may write
/// meanwhile.
pub(super) async fn bring_up_to_date(pool: &PgPool) -> Result<()> {
    let version = NORMALIZER_VERSION as i32;
    let stored = sqlx::query_scalar!("SELECT normalizer_version FROM store_meta")
        .fetch_one(pool)
        .await
        .map_err(store_error)?;
    if stored == version {
        return Ok(());
    }
    let (mut last, mut total) = ((Uuid::nil(), Uuid::nil()), 0);
    loop {
        let mut tx = pool.begin().await.map_err(store_error)?;
        let page = sqlx::query!(
            "SELECT c.org_id, c.id, c.text, s.project_id FROM chunk c
             JOIN turn t ON t.org_id = c.org_id AND t.id = c.turn_id
             JOIN session s ON s.org_id = c.org_id AND s.id = t.session_id
             WHERE (c.org_id, c.id) > ($1, $2) ORDER BY c.org_id, c.id LIMIT $3",
            last.0,
            last.1,
            PAGE,
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(store_error)?;
        let Some(end) = page.last() else {
            break;
        };
        let start = last;
        last = (end.org_id, end.id);
        total += page.len();
        sqlx::query!(
            "DELETE FROM chunk_keyword
             WHERE (org_id, chunk_id) > ($1, $2) AND (org_id, chunk_id) <= ($3, $4)",
            start.0,
            start.1,
            last.0,
            last.1,
        )
        .execute(&mut *tx)
        .await
        .map_err(store_error)?;
        let chunks = page.iter().map(|c| IndexedChunk {
            org_id: c.org_id,
            project_id: c.project_id,
            id: c.id,
            mentions: mentions(&c.text),
        });
        insert(&mut tx, chunks).await?;
        tx.commit().await.map_err(store_error)?;
    }
    let mut tx = pool.begin().await.map_err(store_error)?;
    // Clients keep search results until the revision changes.
    sqlx::query!("UPDATE org_revision SET revision = revision + 1")
        .execute(&mut *tx)
        .await
        .map_err(store_error)?;
    // The version is in the payload of every point.
    outbox::queue_all_sessions(&mut tx).await?;
    sqlx::query!("UPDATE store_meta SET normalizer_version = $1", version)
        .execute(&mut *tx)
        .await
        .map_err(store_error)?;
    tx.commit().await.map_err(store_error)?;
    tracing::info!(chunks = total, version, "keyword index is up to date");
    Ok(())
}
