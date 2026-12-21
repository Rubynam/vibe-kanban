//! [`QdrantIndex`]: the vector index on Qdrant, over gRPC.
//!
//! Every filter starts with the org. An error keeps only the gRPC code, since
//! the message of the server can quote the request.

use std::{collections::HashSet, time::Duration};

use async_trait::async_trait;
use chrono::SecondsFormat;
use qdrant_client::{
    Payload as PointPayload, Qdrant, QdrantError,
    qdrant::{
        Condition, CountPointsBuilder, CreateAliasBuilder, CreateCollectionBuilder,
        CreateFieldIndexCollectionBuilder, DeletePointsBuilder, Distance, FieldType, Filter,
        GetPointsBuilder, PointId, PointStruct, QueryPointsBuilder, SetPayloadPointsBuilder,
        UpsertPointsBuilder, UuidIndexParamsBuilder, Value, VectorParamsBuilder,
        point_id::PointIdOptions, value, vector_output,
    },
};
use url::Url;
use uuid::Uuid;

use crate::{
    auth::ProjectScope,
    domain::{ModelSpec, Payload, PayloadKind},
    ports::{Point, Target, VectorHit, VectorIndex, VectorIndexError, VectorQuery},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TIMEOUT: Duration = Duration::from_secs(30);

/// Every payload field but `org_id`, which gets an index of its own kind.
const FIELDS: [(&str, FieldType); 11] = [
    ("kind", FieldType::Keyword),
    ("session_id", FieldType::Uuid),
    ("project_id", FieldType::Uuid),
    ("status", FieldType::Keyword),
    ("executor", FieldType::Keyword),
    ("active_subagent", FieldType::Keyword),
    ("status_since", FieldType::Datetime),
    ("card_template_version", FieldType::Integer),
    ("model_id", FieldType::Keyword),
    ("dim", FieldType::Integer),
    ("normalizer_version", FieldType::Integer),
];

type Result<T> = std::result::Result<T, VectorIndexError>;

pub struct QdrantIndex {
    client: Qdrant,
    spec: ModelSpec,
    /// Of the alias and all collections. Empty but in tests, which share one
    /// Qdrant.
    prefix: String,
}

impl QdrantIndex {
    /// Does not connect yet.
    pub fn new(url: &Url, spec: ModelSpec) -> Result<Self> {
        Self::with_prefix(url, spec, "")
    }

    pub fn with_prefix(url: &Url, spec: ModelSpec, prefix: &str) -> Result<Self> {
        let client = Qdrant::from_url(url.as_str())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(TIMEOUT)
            // It prints to stdout, where the JSON log goes.
            .skip_compatibility_check()
            .build()
            .map_err(index_error)?;
        Ok(Self {
            client,
            spec,
            prefix: prefix.into(),
        })
    }

    /// What an index of `spec` with this prefix calls the collection of
    /// `version`: how another known model's collection is recognised.
    pub fn collection_name_for(&self, spec: &ModelSpec, version: u32) -> String {
        format!(
            "{}chunk__{}__d{}__v{version}",
            self.prefix,
            spec.slug(),
            spec.dim
        )
    }

    /// The name of the active collection, whichever that is.
    fn alias(&self) -> String {
        format!("{}chunks", self.prefix)
    }

    fn name_of(&self, target: Target<'_>) -> String {
        match target {
            Target::Active => self.alias(),
            Target::Collection(name) => name.into(),
        }
    }

    async fn count_in(&self, collection: &str, filter: Filter) -> Result<u64> {
        let request = CountPointsBuilder::new(collection)
            .filter(filter)
            .exact(true);
        let found = self.client.count(request).await.map_err(index_error)?;
        Ok(found.result.map_or(0, |r| r.count))
    }

    async fn delete(&self, filter: Filter) -> Result<u64> {
        let count = self.count_in(&self.alias(), filter.clone()).await?;
        let request = DeletePointsBuilder::new(self.alias())
            .points(filter)
            .wait(true);
        self.client
            .delete_points(request)
            .await
            .map_err(index_error)?;
        Ok(count)
    }
}

#[async_trait]
impl VectorIndex for QdrantIndex {
    async fn check(&self) -> Result<()> {
        self.client.health_check().await.map_err(index_error)?;
        Ok(())
    }

    fn collection_name(&self, version: u32) -> String {
        self.collection_name_for(&self.spec, version)
    }

    async fn active(&self) -> Result<Option<String>> {
        let aliases = self.client.list_aliases().await.map_err(index_error)?;
        let alias = self.alias();
        Ok(aliases
            .aliases
            .into_iter()
            .find(|a| a.alias_name == alias)
            .map(|a| a.collection_name))
    }

    async fn collections(&self) -> Result<Vec<String>> {
        let found = self.client.list_collections().await.map_err(index_error)?;
        let prefix = format!("{}chunk__", self.prefix);
        let names = found.collections.into_iter().map(|c| c.name);
        let mut names: Vec<String> = names.filter(|name| name.starts_with(&prefix)).collect();
        names.sort_unstable();
        Ok(names)
    }

    async fn create(&self, collection: &str) -> Result<()> {
        let vectors = VectorParamsBuilder::new(self.spec.dim.into(), Distance::Cosine);
        let request = CreateCollectionBuilder::new(collection).vectors_config(vectors);
        match self.client.create_collection(request).await {
            Err(err) if !is_there_already(&err) => return Err(index_error(err)),
            _ => {}
        }
        let tenant = CreateFieldIndexCollectionBuilder::new(collection, "org_id", FieldType::Uuid)
            .field_index_params(UuidIndexParamsBuilder::default().is_tenant(true));
        let others = FIELDS
            .map(|(name, kind)| CreateFieldIndexCollectionBuilder::new(collection, name, kind));
        for request in std::iter::once(tenant).chain(others) {
            self.client
                .create_field_index(request.wait(true))
                .await
                .map_err(index_error)?;
        }
        Ok(())
    }

    async fn activate(&self, collection: &str) -> Result<()> {
        // Qdrant moves an alias that exists.
        self.client
            .create_alias(CreateAliasBuilder::new(collection, self.alias()))
            .await
            .map_err(index_error)?;
        Ok(())
    }

    async fn drop_collection(&self, collection: &str) -> Result<()> {
        match self.client.delete_collection(collection).await {
            Ok(_) => Ok(()),
            Err(err) => match index_error(err) {
                VectorIndexError::NotFound => Ok(()),
                err => Err(err),
            },
        }
    }

    async fn count(&self, collection: &str) -> Result<u64> {
        self.count_in(collection, Filter::default()).await
    }

    async fn existing(&self, collection: &str, ids: &[Uuid]) -> Result<HashSet<Uuid>> {
        let ids: Vec<PointId> = ids.iter().map(|id| id.to_string().into()).collect();
        let request = GetPointsBuilder::new(collection, ids)
            .with_payload(false)
            .with_vectors(false);
        let found = self.client.get_points(request).await.map_err(index_error)?;
        found.result.into_iter().map(|p| uuid(p.id)).collect()
    }

    async fn upsert(&self, target: Target<'_>, points: Vec<Point>) -> Result<()> {
        if points.is_empty() {
            return Ok(());
        }
        let collection = self.name_of(target);
        let points: Vec<PointStruct> = points
            .into_iter()
            .map(|p| {
                let payload = fields(&p.payload.with_model(self.spec));
                PointStruct::new(p.id.to_string(), p.vector, payload)
            })
            .collect();
        self.client
            .upsert_points(UpsertPointsBuilder::new(collection, points).wait(true))
            .await
            .map_err(index_error)?;
        Ok(())
    }

    async fn delete_points(&self, org_id: Uuid, ids: &[Uuid]) -> Result<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let ids = Condition::has_id(ids.iter().map(Uuid::to_string));
        self.delete(Filter::must([of_org(org_id), ids])).await
    }

    async fn delete_session(&self, org_id: Uuid, session_id: Uuid) -> Result<u64> {
        let session = Condition::matches("session_id", session_id.to_string());
        self.delete(Filter::must([of_org(org_id), session])).await
    }

    async fn set_session(&self, payload: &Payload) -> Result<u64> {
        let session = Condition::matches("session_id", payload.session_id.to_string());
        let filter = Filter::must([of_org(payload.org_id), session]);
        let count = self.count_in(&self.alias(), filter.clone()).await?;
        let payload = fields(&payload.clone().with_model(self.spec));
        // The whole payload: `set_payload` would remove a field that is null.
        let request = SetPayloadPointsBuilder::new(self.alias(), payload)
            .points_selector(filter)
            .wait(true);
        self.client
            .overwrite_payload(request)
            .await
            .map_err(index_error)?;
        Ok(count)
    }

    async fn search(&self, org_id: Uuid, query: VectorQuery<'_>) -> Result<Vec<VectorHit>> {
        let mut must = vec![of_org(org_id)];
        if let ProjectScope::Only(ids) = query.projects {
            // An empty list would not limit anything.
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
            must.push(Condition::matches("project_id", ids));
        }
        if let Some(statuses) = query.statuses {
            if statuses.is_empty() {
                return Ok(Vec::new());
            }
            let names: Vec<String> = statuses.iter().map(ToString::to_string).collect();
            must.push(Condition::matches("status", names));
        }
        let mut request = QueryPointsBuilder::new(self.name_of(query.collection))
            .query(query.vector)
            .filter(Filter::must(must))
            .limit(query.limit);
        if let Some(score) = query.min_score {
            request = request.score_threshold(score);
        }
        let found = self.client.query(request).await.map_err(index_error)?;
        let hits = found.result.into_iter().map(|point| {
            Ok(VectorHit {
                chunk_id: uuid(point.id)?,
                score: point.score,
            })
        });
        hits.collect()
    }

    async fn vectors(
        &self,
        target: Target<'_>,
        org_id: Uuid,
        ids: &[Uuid],
    ) -> Result<Vec<(Uuid, Vec<f32>)>> {
        self.vectors_of(target, org_id, ids).await
    }
}

impl QdrantIndex {
    async fn vectors_of(
        &self,
        target: Target<'_>,
        org_id: Uuid,
        ids: &[Uuid],
    ) -> Result<Vec<(Uuid, Vec<f32>)>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<PointId> = ids.iter().map(|id| id.to_string().into()).collect();
        let request = GetPointsBuilder::new(self.name_of(target), ids)
            .with_payload(true)
            .with_vectors(true);
        let found = self.client.get_points(request).await.map_err(index_error)?;
        let org = org_id.to_string();
        let mut vectors = Vec::new();
        for point in found.result {
            // Point ids are unique, but the org is checked like everywhere else.
            let of_org = point.payload.get("org_id").and_then(|v| v.as_str());
            if of_org.map(|s| s.as_str()) != Some(org.as_str()) {
                continue;
            }
            let vector = point.vectors.and_then(|v| v.get_vector());
            if let Some(vector_output::Vector::Dense(dense)) = vector {
                vectors.push((uuid(point.id)?, dense.data));
            }
        }
        Ok(vectors)
    }
}

fn uuid(id: Option<PointId>) -> Result<Uuid> {
    let id = match id.and_then(|id| id.point_id_options) {
        Some(PointIdOptions::Uuid(id)) => id.parse().ok(),
        _ => None,
    };
    id.ok_or_else(|| VectorIndexError::Other("invalid point id".into()))
}

fn of_org(org_id: Uuid) -> Condition {
    Condition::matches("org_id", org_id.to_string())
}

/// Exactly the fields of `payload`, nulls included.
fn fields(payload: &Payload) -> PointPayload {
    let Payload {
        org_id,
        kind,
        session_id,
        project_id,
        status,
        executor,
        active_subagent,
        status_since,
        card_template_version,
        model_id,
        dim,
        normalizer_version,
    } = payload;
    let kind = match kind {
        PayloadKind::Chunk => "chunk",
        PayloadKind::SessionCard => "session_card",
        PayloadKind::Keyword => "keyword",
    };
    let integer = |n: Option<u32>| n.map_or_else(null, |n| i64::from(n).into());
    let text = |s: &Option<String>| s.clone().map_or_else(null, Value::from);
    let mut out = PointPayload::new();
    out.insert("org_id", org_id.to_string());
    out.insert("kind", kind);
    out.insert("session_id", session_id.to_string());
    out.insert("project_id", project_id.to_string());
    out.insert("status", status.as_str());
    out.insert("executor", executor.as_str());
    out.insert("active_subagent", text(active_subagent));
    out.insert(
        "status_since",
        status_since.to_rfc3339_opts(SecondsFormat::AutoSi, true),
    );
    out.insert("card_template_version", integer(*card_template_version));
    out.insert("model_id", text(model_id));
    out.insert("dim", integer(*dim));
    out.insert("normalizer_version", i64::from(*normalizer_version));
    out
}

fn null() -> Value {
    Value {
        kind: Some(value::Kind::NullValue(0)),
    }
}

fn is_there_already(err: &QdrantError) -> bool {
    matches!(err, QdrantError::ResponseError { status }
        if format!("{:?}", status.code()) == "AlreadyExists")
}

fn index_error(err: QdrantError) -> VectorIndexError {
    let status = match &err {
        QdrantError::ResponseError { status }
        | QdrantError::ResourceExhaustedError { status, .. } => status,
        QdrantError::InvalidUri(_) => return VectorIndexError::Other("invalid URL".into()),
        _ => return VectorIndexError::Other("client error".into()),
    };
    let code = format!("{:?}", status.code());
    match code.as_str() {
        "NotFound" => VectorIndexError::NotFound,
        // The client says `Internal` when it cannot connect, and `Unknown` or
        // `Cancelled` when the connection breaks.
        "Unavailable" | "Internal" | "Unknown" | "Cancelled" | "DeadlineExceeded"
        | "ResourceExhausted" | "Aborted" => VectorIndexError::Unavailable(code),
        _ => VectorIndexError::Other(code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::EmbedderType;

    #[test]
    fn the_qwen_collection_keeps_its_name() {
        let url = Url::parse("http://localhost:6334").unwrap();
        let index = QdrantIndex::new(&url, EmbedderType::default().spec()).unwrap();
        assert_eq!(
            index.collection_name(1),
            "chunk__qwen3-embedding-0-6b__d1024__v1"
        );
    }
}
