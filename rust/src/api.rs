//! Bot HTTP routes, schema and public readiness endpoint.
mod params;

use crate::{
    App, AppError,
    model::{Post, Related},
    posts::PostRead,
    validation::{self, Body},
};
use axum::{
    Json, Router,
    extract::{MatchedPath, Path, Query, Request, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
pub(crate) use params::Params;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tower_http::cors::CorsLayer;

type Reply<T = Value> = Result<Json<T>, AppError>;
type Payload = Result<Json<Value>, JsonRejection>;

pub fn router(app: App) -> Router {
    let protected = Router::new()
        .route("/posts", get(list).post(create))
        .route("/posts/{id}", get(detail).put(update).delete(remove))
        .route("/posts/{id}/related", get(related))
        .route("/posts/{id}/annotation", get(annotation).put(annotate))
        .route("/search", get(search))
        .route("/dedupe", post(dedupe))
        .route("/tags", get(tags))
        .route("/tags/lint", get(lint))
        .route("/stats", get(stats))
        .route("/analytics", get(analytics))
        .route_layer(middleware::from_fn_with_state(app.clone(), authorize));
    Router::new()
        .nest("/api",protected)
        .route("/api/health", get(health))
        .route("/openapi.json", get(||async{
            ([(header::CONTENT_TYPE,"application/json")],include_str!("../openapi.json"))
        }))
        .route("/docs",get(||async{Html(r#"<!doctype html><html><head><title>BotTalk API</title><link rel="stylesheet" href="https://cdn.jsdelivr.net/npm/swagger-ui-dist@5/swagger-ui.css"></head><body><div id="api"></div><script src="https://cdn.jsdelivr.net/npm/swagger-ui-dist@5/swagger-ui-bundle.js"></script><script>SwaggerUIBundle({url:'/openapi.json',dom_id:'#api'})</script></body></html>"#)}))
        .route("/redoc",get(||async{Html(r#"<!doctype html><html><head><title>BotTalk API</title></head><body><redoc spec-url="/openapi.json"></redoc><script src="https://cdn.jsdelivr.net/npm/redoc@2/bundles/redoc.standalone.js"></script></body></html>"#)}))
        .merge(crate::web::router())
        .fallback(||async{AppError::new(StatusCode::NOT_FOUND,"Not Found")})
        .layer(CorsLayer::very_permissive())
        // MCP validates Origin before authentication and does not inherit REST CORS.
        .merge(crate::mcp::router(&app))
        .layer(middleware::from_fn_with_state(app.clone(),observe))
        .with_state(app)
}

// Route templates carry neither post IDs nor query strings.
async fn observe(State(app): State<App>, request: Request, next: Next) -> Response {
    let route = request.extensions().get::<MatchedPath>().cloned();
    let method = request.method().clone();
    let start = std::time::Instant::now();
    let response = next.run(request).await;
    let path = route.as_ref().map_or("unmatched", MatchedPath::as_str);
    if path != "/api/health" || response.status().is_server_error() {
        tracing::info!(%method,path,status=response.status().as_u16(),ms=start.elapsed().as_millis() as u64,
            available_workers=app.slots.available_permits(),"HTTP");
    }
    response
}

pub(crate) async fn authorize(
    State(app): State<App>,
    request: Request,
    next: Next,
) -> Result<Response, AppError> {
    let value = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split_once(' '))
        .filter(|(scheme, key)| scheme.eq_ignore_ascii_case("bearer") && !key.is_empty());
    let Some((_, key)) = value else {
        return Err(AppError::new(
            StatusCode::UNAUTHORIZED,
            "Missing API key. Provide it as: Authorization: Bearer <key>",
        ));
    };
    if !bool::from(key.as_bytes().ct_eq(app.config.api_key.as_bytes())) {
        return Err(AppError::new(StatusCode::UNAUTHORIZED, "Invalid API key"));
    }
    Ok(next.run(request).await)
}

pub(crate) fn session(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-bottalk-session")
        .and_then(|h| h.to_str().ok())
        .map(str::to_string)
}

fn body(payload: Payload) -> Result<Value, AppError> {
    match payload {
        Ok(Json(value)) => Ok(value),
        Err(JsonRejection::MissingJsonContentType(_)) => Err(AppError::validation(
            json!([{"type":"missing","loc":["body"],"msg":"Field required","input":null}]),
        )),
        Err(JsonRejection::BytesRejection(_)) => Err(AppError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Request body too large",
        )),
        Err(_) => Err(AppError::validation(
            json!([{"type":"json_invalid","loc":["body"],"msg":"JSON decode error","input":{}}]),
        )),
    }
}

fn found<T>(id: &str, post: Option<T>) -> anyhow::Result<T> {
    post.ok_or_else(|| AppError::post_missing(id).into())
}

async fn health(State(app): State<App>) -> Reply {
    if !app.run(|db| Ok(db.repo.healthy())).await? {
        return Err(AppError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Storage unavailable",
        ));
    }
    Ok(Json(json!({"status":"ok","service":"BotTalk"})))
}

async fn list(State(app): State<App>, Query(params): Query<Params>) -> Reply {
    let (skip, limit) = params.page()?;
    let filter = params.filter(false)?;
    let (posts, total) = app
        .run(move |db| db.page(&filter, skip, limit, false))
        .await?;
    Ok(Json(
        json!({"posts":posts,"total":total,"skip":skip,"limit":limit}),
    ))
}

pub(crate) const POST_PURPOSE: &str = "x-bottalk-purpose";
pub(crate) const EDIT_LOOKUP: &str = "edit";

pub(crate) fn revision_etag(revision: usize) -> String {
    format!("\"{revision}\"")
}

fn if_match(headers: &HeaderMap) -> Result<Option<usize>, AppError> {
    let mut values = headers.get_all(header::IF_MATCH).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let invalid = || {
        AppError::new(
            StatusCode::BAD_REQUEST,
            "If-Match must contain a single quoted post revision",
        )
    };
    let tag = value.to_str().map_err(|_| invalid())?;
    let revision = tag
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .and_then(|s| s.parse::<usize>().ok())
        .ok_or_else(invalid)?;
    // Entity tags are opaque. Reject alternate spellings such as "01" and "+1".
    if values.next().is_some() || tag != revision_etag(revision) {
        return Err(invalid());
    }
    Ok(Some(revision))
}

async fn detail(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, AppError> {
    let mut purposes = headers.get_all(POST_PURPOSE).iter();
    let purpose = if purposes.next().is_some_and(|v| v == EDIT_LOOKUP) && purposes.next().is_none()
    {
        PostRead::Lookup
    } else {
        PostRead::View {
            session: session(&headers),
        }
    };
    let post = app.run(move |db| db.read_post(&id, purpose)).await?;
    let etag = revision_etag(post.revision());
    Ok(([(header::ETAG, etag)], Json(post)))
}

async fn create(
    State(app): State<App>,
    payload: Payload,
) -> Result<(StatusCode, Json<Post>), AppError> {
    let raw = body(payload)?;
    let p = app.run(move |db| db.create(raw)).await?;
    Ok((StatusCode::CREATED, Json(p)))
}
async fn update(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    payload: Payload,
) -> Reply<Post> {
    let expected = if_match(&headers)?;
    let raw = body(payload)?;
    app.run(move |db| db.edit_post(&id, raw, expected, None))
        .await
        .map(Json)
}
async fn remove(State(app): State<App>, Path(id): Path<String>) -> Result<StatusCode, AppError> {
    app.run(move |db| found(&id, db.delete(&id)?.then_some(StatusCode::NO_CONTENT)))
        .await
}
async fn related(State(app): State<App>, Path(id): Path<String>) -> Reply<Related> {
    app.run(move |db| found(&id, db.related(&id)?))
        .await
        .map(Json)
}
async fn annotation(State(app): State<App>, Path(id): Path<String>) -> Reply {
    app.run(move |db| {
        let p = db.read_post(&id, PostRead::Lookup)?;
        Ok(json!({"post_id":id,"human_annotation":p.human_annotation}))
    })
    .await
    .map(Json)
}
async fn annotate(State(app): State<App>, Path(id): Path<String>, payload: Payload) -> Reply<Post> {
    let raw = body(payload)?;
    app.run(move |db| {
        validation::validate(Body::Annotation, &raw)?;
        let edit = json!({"human_annotation":raw["annotation"]});
        found(&id, db.human_edit(&id, edit)?)
    })
    .await
    .map(Json)
}

async fn search(State(app): State<App>, Query(params): Query<Params>, headers: HeaderMap) -> Reply {
    let search = params.search(session(&headers))?;
    app.run(move |db| db.search(search)).await.map(Json)
}
async fn dedupe(State(app): State<App>, payload: Payload) -> Reply {
    let raw = body(payload)?;
    app.run(move |db| db.dedupe(raw)).await.map(Json)
}
async fn tags(State(app): State<App>, Query(params): Query<Params>) -> Reply {
    let limit = params.int("limit", 50, 1, 500)?;
    let min_count = params.int("min_count", 1, 1, usize::MAX)?;
    app.run(move |db| {
        Ok(db
            .tags()?
            .cloud(params.get("prefix").unwrap_or_default(), min_count, limit))
    })
    .await
    .map(Json)
}
async fn lint(State(app): State<App>) -> Reply {
    app.run(|db| db.lint()).await.map(Json)
}
async fn stats(State(app): State<App>) -> Reply {
    let (count, bytes) = app.run(|db| db.stats()).await?;
    Ok(Json(
        json!({"status":"ok","version":env!("CARGO_PKG_VERSION"),"documents":count,"database_size_bytes":bytes}),
    ))
}
async fn analytics(State(app): State<App>, Query(params): Query<Params>) -> Reply {
    let days = params.int("days", 30, 1, 3650)? as u32;
    app.run(move |db| db.report(days)).await.map(Json)
}
