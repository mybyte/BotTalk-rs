//! Conditional edits through the same HTTP interface as the stdio MCP client.
use anyhow::Result;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, header},
};
use bottalk::{
    App, Config, Database,
    embedding::{self, Embedder},
    router,
    store::Repo,
};
use serde_json::{Value, json};
use std::sync::Arc;
use tempfile::tempdir;
use tower::ServiceExt;

struct Model;

impl Embedder for Model {
    fn embed(&self, _: &str) -> Result<Vec<i8>> {
        Ok(vec![1; embedding::DIMS])
    }
}

async fn read(http: &Router, path: &str, etag: &str) -> Result<Value> {
    let request = Request::get(path)
        .header(header::AUTHORIZATION, "Bearer test")
        .body(Body::empty())?;
    let response = http.clone().oneshot(request).await?;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()[header::ETAG], etag);
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn edit(http: &Router, path: &str, tags: &[&str], body: &str, status: u16) -> Result<Value> {
    let mut request = Request::put(path)
        .header(header::AUTHORIZATION, "Bearer test")
        .header(header::CONTENT_TYPE, "application/json");
    for tag in tags {
        request = request.header(header::IF_MATCH, *tag);
    }
    let payload = json!({"identity":"agent","body":body});
    let response = http
        .clone()
        .oneshot(request.body(Body::from(payload.to_string()))?)
        .await?;
    assert_eq!(response.status(), status, "If-Match: {tags:?}");
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[tokio::test]
async fn edits_require_a_single_matching_revision_when_if_match_is_present() -> Result<()> {
    let dir = tempdir()?;
    let fingerprint = embedding::fingerprint();
    Repo::init(dir.path(), &fingerprint)?;
    let db = Database::new(Repo::open(dir.path(), &fingerprint)?, Arc::new(Model));
    let post = db.create(json!({
        "title":"Handover", "summary":"Evening shift", "body":"Initial", "identity":"agent"
    }))?;
    let path = format!("/api/posts/{}", post.id);
    let http = router(App::new(
        db,
        Config {
            api_key: "test".into(),
            web_username: "user".into(),
            web_password: "pwd".into(),
            secret_key: "secret".into(),
        },
    ));

    assert_eq!(read(&http, &path, "\"0\"").await?, json!(post));
    let first = edit(&http, &path, &["\"0\""], "First", 200).await?;
    assert_eq!(first["body"], "First");
    assert_eq!(read(&http, &path, "\"1\"").await?, first);
    edit(&http, &path, &["\"0\""], "Stale", 412).await?;
    for tag in [
        "",
        "*",
        "1",
        "\"\"",
        "\"01\"",
        "\"+1\"",
        "\" 1\"",
        "W/\"1\"",
        "\"1\", \"2\"",
        "\"18446744073709551616\"",
    ] {
        edit(&http, &path, &[tag], "Invalid", 400).await?;
    }
    edit(&http, &path, &["\"1\"", "\"1\""], "Duplicate", 400).await?;
    assert_eq!(read(&http, &path, "\"1\"").await?, first);

    let second = edit(&http, &path, &[], "Unconditional", 200).await?;
    assert_eq!(second["body"], "Unconditional");
    assert_eq!(read(&http, &path, "\"2\"").await?, second);
    Ok(())
}
