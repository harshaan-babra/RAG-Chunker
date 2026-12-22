//! Conversions stored in Postgres, keyed by the SHA-256 of the uploaded bytes.

use serde_json::Value;
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

use crate::chunk::Chunk;
use crate::convert::Converted;

/// A stored conversion and the chunk budget its chunks were cut with.
#[derive(sqlx::FromRow)]
pub struct Stored {
    pub id: Uuid,
    pub metadata: Option<Value>,
    pub markdown: String,
    pub chunks: Value,
    /// NULL for rows chunked before the budget was recorded.
    pub chunk_tokens: Option<i32>,
}

/// The stored conversion of these bytes, if any.
pub async fn find(pool: &PgPool, sha256: &[u8]) -> Result<Option<Stored>, sqlx::Error> {
    sqlx::query_as("SELECT id, metadata, markdown, chunks, chunk_tokens FROM documents WHERE sha256 = $1")
        .bind(sha256)
        .fetch_optional(pool)
        .await
}

/// Replaces a document's chunks after they were re-cut with a new budget.
pub async fn update_chunks(pool: &PgPool, id: Uuid, chunks: &[Chunk], budget: i32) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE documents SET chunks = $1, chunk_tokens = $2 WHERE id = $3")
        .bind(Json(chunks))
        .bind(budget)
        .bind(id)
        .execute(pool)
        .await
        .map(drop)
}

/// Stores a new conversion. Returns None when a concurrent upload of the same bytes won the race.
pub async fn insert(
    pool: &PgPool,
    filename: &str,
    content_type: Option<&str>,
    data: &[u8],
    converted: &Converted,
    chunks: &[Chunk],
    budget: i32,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO documents (filename, content_type, data, markdown, chunks, metadata, chunk_tokens)
         VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT (sha256) DO NOTHING RETURNING id",
    )
    .bind(filename)
    .bind(content_type)
    .bind(data)
    .bind(&converted.markdown)
    .bind(Json(chunks))
    .bind(converted.metadata.as_ref().map(Json))
    .bind(budget)
    .fetch_optional(pool)
    .await
}
