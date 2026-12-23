mod chunk;
mod convert;
mod error;
mod pdf;
mod process;
mod store;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Multipart, State},
    routing::post,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, postgres::PgConnectOptions};
use tower_http::trace::{DefaultMakeSpan, DefaultOnResponse, TraceLayer};
use tracing::{Level, info, instrument};
use tracing_subscriber::EnvFilter;

use error::AppError;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "olympia=info,tower_http=info".into()))
        .init();

    // DATABASE_URL wins; otherwise the standard libpq variables (PGHOST, PGPORT, PGUSER,
    // PGPASSWORD, PGDATABASE, PGSSLMODE, ...) are read, defaulting to localhost:5432.
    let options = match std::env::var("DATABASE_URL") {
        Ok(url) => url.parse()?,
        Err(_) => PgConnectOptions::new(),
    };
    let pool = PgPool::connect_with(options).await?;
    sqlx::migrate!().run(&pool).await?;
    // Read now so a bad CHUNK_MAX_TOKENS fails at boot, not on the first upload.
    info!(max_tokens = *chunk::MAX_TOKENS, "chunk budget");
    // The tokenizer loads lazily (~0.3s); do it now so the first upload doesn't pay for it.
    tiktoken_rs::cl100k_base_singleton();
    convert::warm_up().await;

    let app = Router::new()
        .route("/documents", post(upload))
        .layer(DefaultBodyLimit::max(100 * 1024 * 1024))
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(DefaultMakeSpan::new().level(Level::INFO))
                .on_response(DefaultOnResponse::new().level(Level::INFO)),
        )
        .with_state(pool);

    let addr = std::env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:3000".into());
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    info!(%addr, "listening");
    axum::serve(listener, app).await?;
    Ok(())
}

#[instrument(skip_all)]
async fn upload(State(pool): State<PgPool>, mut multipart: Multipart) -> Result<Json<Value>, AppError> {
    while let Some(field) = multipart.next_field().await? {
        let Some(filename) = field.file_name().map(str::to_string) else { continue };
        let content_type = field.content_type().map(str::to_string);
        let data = field.bytes().await?;

        // Same bytes were converted the same way before: hand back the stored result.
        let hash = Sha256::digest(&data);
        let ext = convert::extension(&filename);
        let budget = *chunk::MAX_TOKENS as i32;
        // Hits answer with the caller's own filename: the first uploader's name and id stay private.
        if let Some(stored) = store::find(&pool, &hash, &ext).await? {
            let id = stored.id;
            if stored.chunk_tokens == Some(budget) {
                info!(%id, filename, "duplicate upload, returning stored result");
                return Ok(respond(&filename, stored.metadata, stored.markdown, stored.chunks));
            }
            // Chunk budget changed since: re-chunk the stored markdown, still skipping conversion.
            let chunks = chunk::chunk(&stored.markdown);
            store::update_chunks(&pool, id, &chunks, budget).await?;
            info!(%id, filename, chunks = chunks.len(), "duplicate upload, re-chunked stored markdown");
            return Ok(respond(&filename, stored.metadata, stored.markdown, json!(chunks)));
        }

        let converted = convert::to_markdown(&filename, &data).await?;
        let chunks = chunk::chunk(&converted.markdown);
        match store::insert(&pool, &filename, content_type.as_deref(), &data, &converted, &chunks, budget).await? {
            Some(id) => info!(%id, filename, bytes = data.len(), chunks = chunks.len(), "document stored"),
            None => info!(filename, "concurrent duplicate upload, result not stored"),
        }
        return Ok(respond(&filename, converted.metadata, converted.markdown, json!(chunks)));
    }
    Err(AppError::MissingFile)
}

fn respond(filename: &str, metadata: Option<Value>, markdown: String, chunks: Value) -> Json<Value> {
    Json(json!({ "filename": filename, "metadata": metadata, "markdown": markdown, "chunks": chunks }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, extract::FromRequest, http::Request};

    /// Posts one multipart field to the handler; `filename: None` sends a plain form field.
    async fn post(pool: &PgPool, filename: Option<&str>, body: &str) -> Result<Value, AppError> {
        let disposition = match filename {
            Some(f) => format!("form-data; name=\"file\"; filename=\"{f}\""),
            None => "form-data; name=\"note\"".to_string(),
        };
        let body = format!("--X\r\nContent-Disposition: {disposition}\r\n\r\n{body}\r\n--X--\r\n");
        let request = Request::post("/documents")
            .header("content-type", "multipart/form-data; boundary=X")
            .body(Body::from(body))
            .unwrap();
        let multipart = Multipart::from_request(request, &()).await.unwrap();
        upload(State(pool.clone()), multipart).await.map(|Json(v)| v)
    }

    async fn rows(pool: &PgPool) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM documents").fetch_one(pool).await.unwrap()
    }

    #[sqlx::test]
    async fn converts_once_then_serves_stored_result(pool: PgPool) {
        let md = "# Guide\n\nStep one.\n";
        let first = post(&pool, Some("a.md"), md).await.unwrap();
        assert_eq!(first["filename"], "a.md");
        assert_eq!(first["chunks"], json!([{ "heading_path": ["Guide"], "content": "Step one." }]));
        assert_eq!(rows(&pool).await, 1);

        // Same bytes under another name: the stored row is returned as-is (the marker proves
        // nothing was re-chunked), with the caller's filename.
        sqlx::query(r#"UPDATE documents SET chunks = '["stored"]'"#).execute(&pool).await.unwrap();
        let second = post(&pool, Some("b.md"), md).await.unwrap();
        assert_eq!(second["filename"], "b.md");
        assert_eq!(second["chunks"], json!(["stored"]));
        assert_eq!(rows(&pool).await, 1);

        // Chunks cut with another budget are re-cut from the stored markdown and the budget recorded.
        sqlx::query("UPDATE documents SET chunk_tokens = NULL").execute(&pool).await.unwrap();
        let third = post(&pool, Some("c.md"), md).await.unwrap();
        assert_eq!(third["chunks"], first["chunks"]);
        let (chunks, budget): (Value, Option<i32>) =
            sqlx::query_as("SELECT chunks, chunk_tokens FROM documents").fetch_one(&pool).await.unwrap();
        assert_eq!(chunks, first["chunks"]);
        assert_eq!(budget, Some(*chunk::MAX_TOKENS as i32));

        assert!(matches!(post(&pool, None, md).await, Err(AppError::MissingFile)));
    }
    #[sqlx::test]
    async fn same_bytes_with_another_extension_convert_again(pool: PgPool) {
        let text = "# Guide\n\nStep one.\n";
        // As .txt every line stays literal text, so there is no heading.
        let txt = post(&pool, Some("notes.txt"), text).await.unwrap();
        assert_eq!(txt["chunks"][0]["heading_path"], json!([]));
        // As .md the same bytes must go through the markdown path, not reuse the .txt result.
        let md = post(&pool, Some("notes.MD"), text).await.unwrap();
        assert_eq!(md["chunks"], json!([{ "heading_path": ["Guide"], "content": "Step one." }]));
        assert_eq!(rows(&pool).await, 2);
        // The extension is matched case-insensitively, like the converter picks it.
        post(&pool, Some("again.md"), text).await.unwrap();
        assert_eq!(rows(&pool).await, 2);
    }
    #[sqlx::test]
    async fn nul_characters_are_dropped_not_a_server_error(pool: PgPool) {
        // Postgres text and jsonb reject U+0000; UTF-16 text without a BOM is full of them.
        let txt = post(&pool, Some("a.txt"), "Step\0 one").await.unwrap();
        assert_eq!(txt["markdown"], "Step one");
        // A YAML "\0" escape puts one in the metadata, which goes to jsonb.
        let md = post(&pool, Some("a.md"), "---\ntitle: \"a\\0b\"\n---\nbody\0\n").await.unwrap();
        assert_eq!(md["metadata"], json!({ "title": "ab" }));
        assert_eq!(md["markdown"], "body\n");
        assert_eq!(rows(&pool).await, 2);
    }
}
