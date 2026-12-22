//! The index of chunk vectors, made from the record store and replaceable
//! from it (AD-2). It holds vectors and the filter record, never text.
//!
//! A collection holds the vectors of one model. One collection is active: the
//! one that searches and all changes but `upsert` go to.

use std::collections::HashSet;

use async_trait::async_trait;
use thiserror::Error;
use uuid::Uuid;

use crate::{
    auth::ProjectScope,
    domain::{Payload, SessionStatus},
};

/// Carries a code, not the index's own message.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VectorIndexError {
    /// The same request may succeed later.
    #[error("vector index unavailable ({0})")]
    Unavailable(String),
    /// There is no such collection, or no active one. It has to be rebuilt.
    #[error("the collection does not exist")]
    NotFound,
    #[error("vector index failed ({0})")]
    Other(String),
}

type Result<T> = std::result::Result<T, VectorIndexError>;

#[derive(Debug, Clone, PartialEq)]
pub struct Point {
    /// The chunk id.
    pub id: Uuid,
    pub vector: Vec<f32>,
    /// Of the chunk's session. The index fills in the model fields.
    pub payload: Payload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target<'a> {
    Active,
    Collection(&'a str),
}

#[derive(Debug, Clone)]
pub struct VectorQuery<'a> {
    /// The collection searched. Search pins the one it checked.
    pub collection: Target<'a>,
    pub projects: &'a ProjectScope,
    /// `None` for any.
    pub statuses: Option<&'a [SessionStatus]>,
    pub vector: Vec<f32>,
    pub limit: u64,
    /// Cosine similarity.
    pub min_score: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VectorHit {
    pub chunk_id: Uuid,
    pub score: f32,
}

/// Every write has taken effect when it returns.
#[async_trait]
pub trait VectorIndex: Send + Sync {
    /// Fails if the index does not answer now.
    async fn check(&self) -> Result<()>;

    /// The name of version `version` of the collection for the current model.
    fn collection_name(&self, version: u32) -> String;
    /// The active collection, which may be one for another model.
    async fn active(&self) -> Result<Option<String>>;
    /// Every collection of chunks, for any model, sorted.
    async fn collections(&self) -> Result<Vec<String>>;
    /// Makes an empty collection, not active yet, or completes one that a
    /// stopped `create` left.
    async fn create(&self, collection: &str) -> Result<()>;
    /// Makes it the active one instead of the current one, in one step.
    async fn activate(&self, collection: &str) -> Result<()>;
    /// Fine if it does not exist.
    async fn drop_collection(&self, collection: &str) -> Result<()>;
    /// How many points it has.
    async fn count(&self, collection: &str) -> Result<u64>;
    /// Which of `ids` it has.
    async fn existing(&self, collection: &str, ids: &[Uuid]) -> Result<HashSet<Uuid>>;

    /// Adds points, or replaces those with the same id.
    async fn upsert(&self, target: Target<'_>, points: Vec<Point>) -> Result<()>;
    /// Returns how many points there were, like the next two.
    async fn delete_points(&self, org_id: Uuid, ids: &[Uuid]) -> Result<u64>;
    async fn delete_session(&self, org_id: Uuid, session_id: Uuid) -> Result<u64>;
    /// Replaces the payload of all points of the session in `payload`. Their
    /// vectors stay. The active collection must be one for the current model.
    async fn set_session(&self, payload: &Payload) -> Result<u64>;

    /// Best first. No projects means no hits.
    async fn search(&self, org_id: Uuid, query: VectorQuery<'_>) -> Result<Vec<VectorHit>>;

    /// The vectors of those of the points `ids` of the org that `target`
    /// has, in no particular order. They point the same way as those that were
    /// upserted, but may have another length: compare them by cosine only.
    async fn vectors(
        &self,
        target: Target<'_>,
        org_id: Uuid,
        ids: &[Uuid],
    ) -> Result<Vec<(Uuid, Vec<f32>)>>;
}
