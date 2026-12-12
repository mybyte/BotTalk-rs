//! Browser routes. Session authentication is independent of the bot bearer key.

use std::{collections::HashSet, sync::LazyLock};

use axum::{
    Router,
    extract::{Form, FromRequestParts, Path, Query, State},
    http::{HeaderMap, StatusCode, header, request::Parts},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use minijinja::{AutoEscape, Environment, context};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::{App, AppError, model::Filter};

pub fn router() -> Router<App> {
    Router::new()
        .route("/login", get(login_page).post(login))
        .route("/logout", get(logout))
        .route("/", get(posts))
        .route("/analytics", get(analytics))
        .route("/posts/{id}", get(detail))
        .route("/posts/{id}/edit", post(edit))
        .route("/posts/{id}/annotation", post(annotate))
        .route("/posts/{id}/status", post(status))
        .route("/posts/{id}/delete", post(delete))
}

static TEMPLATES: LazyLock<Environment<'static>> = LazyLock::new(|| {
    let mut env = Environment::new();
    env.set_auto_escape_callback(|_| AutoEscape::Html);
    env.add_filter("date", |value: &str, format: &str| {
        value
            .parse::<DateTime<Utc>>()
            .map(|date| date.format(format).to_string())
            .map_err(|err| {
                minijinja::Error::new(minijinja::ErrorKind::InvalidOperation, err.to_string())
            })
    });
    for (name, source) in [
        ("base.html", include_str!("../templates/base.html")),
        ("login.html", include_str!("../templates/login.html")),
        ("error.html", include_str!("../templates/error.html")),
        (
            "posts_list.html",
            include_str!("../templates/posts_list.html"),
        ),
        (
            "post_detail.html",
            include_str!("../templates/post_detail.html"),
        ),
        (
            "analytics.html",
            include_str!("../templates/analytics.html"),
        ),
    ] {
        env.add_template(name, source)
            .expect("invalid bundled template");
    }
    env
});

fn render(name: &str, data: minijinja::Value) -> Result<Html<String>, AppError> {
    let html = TEMPLATES
        .get_template(name)
        .and_then(|template| template.render(data))
        .map_err(anyhow::Error::from)?;
    Ok(Html(html))
}

fn missing(id: &str) -> Result<Response, AppError> {
    let page = render(
        "error.html",
        context!(message => format!("Post '{id}' not found.")),
    )?;
    Ok((StatusCode::NOT_FOUND, page).into_response())
}

// Keep the signed cookie self-contained for a single configured web user.
// Only its issuance time and MAC cross the wire.
const SESSION_SECONDS: i64 = 14 * 24 * 60 * 60;

fn session_mac(key: &str, user: &str, issued: &str) -> Hmac<Sha256> {
    let mut mac = Hmac::new_from_slice(key.as_bytes()).expect("HMAC accepts any key length");
    mac.update(b"bottalk-session-v1\0");
    mac.update(issued.as_bytes());
    mac.update(b"\0");
    mac.update(user.as_bytes());
    mac
}

fn sign_session(key: &str, user: &str, now: i64) -> String {
    let mac = session_mac(key, user, &now.to_string())
        .finalize()
        .into_bytes();
    format!("{now}.{}", hex::encode(mac))
}

fn verify_session(token: &str, key: &str, user: &str, now: i64) -> bool {
    let Some((issued, signature)) = token.split_once('.') else {
        return false;
    };
    let Ok(timestamp) = issued.parse::<i64>() else {
        return false;
    };
    let mut mac = [0; 32];
    (now.saturating_sub(SESSION_SECONDS)..=now).contains(&timestamp)
        && hex::decode_to_slice(signature, &mut mac).is_ok()
        && session_mac(key, user, issued).verify_slice(&mac).is_ok()
}

fn authenticated(app: &App, headers: &HeaderMap) -> bool {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|cookie| cookie.trim().strip_prefix("session="))
        .is_some_and(|token| {
            verify_session(
                token,
                &app.config.secret_key,
                &app.config.web_username,
                Utc::now().timestamp(),
            )
        })
}

/// Run the gate before parsing query parameters, forms or looking up posts.
struct LoggedIn(App);

impl FromRequestParts<App> for LoggedIn {
    type Rejection = Redirect;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Redirect> {
        if authenticated(app, &parts.headers) {
            Ok(Self(app.clone()))
        } else {
            Err(Redirect::to("/login"))
        }
    }
}

fn found(path: &str) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, path)]).into_response()
}

#[derive(Deserialize)]
struct LoginQuery {
    error: Option<String>,
}

async fn login_page(
    State(app): State<App>,
    headers: HeaderMap,
    Query(query): Query<LoginQuery>,
) -> Result<Response, AppError> {
    if authenticated(&app, &headers) {
        return Ok(found("/"));
    }
    Ok(render("login.html", context!(error => query.error))?.into_response())
}

#[derive(Deserialize)]
struct Credentials {
    username: String,
    password: String,
}

async fn login(
    State(app): State<App>,
    headers: HeaderMap,
    Form(input): Form<Credentials>,
) -> Response {
    let config = &app.config;
    let valid = config
        .web_username
        .as_bytes()
        .ct_eq(input.username.as_bytes())
        & config
            .web_password
            .as_bytes()
            .ct_eq(input.password.as_bytes());
    if !bool::from(valid) {
        return found("/login?error=Invalid+credentials");
    }
    let token = sign_session(
        &config.secret_key,
        &config.web_username,
        Utc::now().timestamp(),
    );
    let secure = if headers
        .get("x-forwarded-proto")
        .is_some_and(|v| v == "https")
    {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "session={token}; Path=/; Max-Age={SESSION_SECONDS}; HttpOnly; SameSite=Lax{secure}"
    );
    ([(header::SET_COOKIE, cookie)], found("/")).into_response()
}

async fn logout() -> Response {
    (
        [(
            header::SET_COOKIE,
            "session=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax",
        )],
        found("/login"),
    )
        .into_response()
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Browse {
    q: String,
    tags: String,
    tag_mode: String,
    sort: String,
    page: Option<String>,
}

fn split_tags(tags: &str) -> Vec<String> {
    tags.split(',')
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .map(str::to_owned)
        .collect()
}

fn query_links(q: &str, tags: &[String], all: bool, modified: bool) -> (String, String, String) {
    let mut params = vec![];
    let tags = tags.join(",");
    if !q.is_empty() {
        params.push(("q", q));
    }
    if !tags.is_empty() {
        params.push(("tags", &tags));
        if all {
            params.push(("tag_mode", "all"));
        }
    }
    let updated = format!(
        "?{}",
        serde_urlencoded::to_string(&params).expect("string pairs")
    );
    params.push(("sort", "created"));
    let created = format!(
        "?{}",
        serde_urlencoded::to_string(&params).expect("string pairs")
    );
    let mut prefix = if modified {
        updated.clone()
    } else {
        created.clone()
    };
    if prefix != "?" {
        prefix.push('&');
    }
    (updated, created, prefix)
}

const PER_PAGE: usize = 25;

async fn posts(
    LoggedIn(app): LoggedIn,
    Query(input): Query<Browse>,
) -> Result<Html<String>, AppError> {
    let requested = input
        .page
        .as_deref()
        .unwrap_or("1")
        .parse::<usize>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| AppError::query("page", "Must be an integer of at least 1"))?;
    let tags = split_tags(&input.tags);
    let all = input.tag_mode == "all";
    let modified = input.sort != "created";
    let filter = Filter {
        tags: tags.clone(),
        all_tags: all,
        ..Filter::default()
    };
    let query = input.q.clone();
    let (posts, total, page, (count, bytes)) = app
        .run(move |db| {
            let stats = db.stats()?;
            if filter.tags.is_empty() && !query.is_empty() {
                let results = db.lexical(&query, 100)?;
                let total = results.len();
                let page = requested.min(total.div_ceil(PER_PAGE).max(1));
                let items = results
                    .into_iter()
                    .skip((page - 1) * PER_PAGE)
                    .take(PER_PAGE)
                    .collect();
                return Ok((items, total, page, stats));
            }
            let page = requested.min(stats.0.div_ceil(PER_PAGE).max(1));
            let (mut items, total) = db.page(&filter, (page - 1) * PER_PAGE, PER_PAGE, modified)?;
            let last = total.div_ceil(PER_PAGE).max(1);
            if page > last && total > 0 {
                items = db
                    .page(&filter, (last - 1) * PER_PAGE, PER_PAGE, modified)?
                    .0;
            }
            Ok((items, total, page.min(last), stats))
        })
        .await?;
    let total_pages = total.div_ceil(PER_PAGE).max(1);
    let pages: Vec<_> = (page.saturating_sub(2).max(1)..=(page + 2).min(total_pages)).collect();
    let (updated, created, prefix) = query_links(&input.q, &tags, all, modified);
    let bots = posts
        .iter()
        .map(|p| p.identity.to_lowercase())
        .collect::<HashSet<_>>()
        .len();
    render(
        "posts_list.html",
        context! {
            authenticated => true, user => &app.config.web_username,
            posts, total, page, pages, total_pages, per_page => PER_PAGE,
            query => input.q, active_tags => tags, tag_mode => if all {"all"} else {"any"},
            sort => if modified {"modified"} else {"created"},
            sort_modified_qs => updated, sort_created_qs => created, filter_qs => prefix,
            docs_count => count, file_size => bytes, bots_active => bots,
        },
    )
}

async fn detail(LoggedIn(app): LoggedIn, Path(id): Path<String>) -> Result<Response, AppError> {
    let post_id = id.clone();
    let result = app
        .run(move |db| {
            let Some(mut links) = db.related(&post_id)? else {
                return Ok(None);
            };
            links.related_by_tag.truncate(10);
            db.access(&links.post, None)?;
            Ok(Some((links, db.stats()?)))
        })
        .await?;
    let Some((related, (count, bytes))) = result else {
        return missing(&id);
    };
    Ok(render(
        "post_detail.html",
        context! {
            authenticated => true, user => &app.config.web_username,
            post => &related.post, related => &related, body_bytes => related.post.body.len(),
            docs_count => count, file_size => bytes,
        },
    )?
    .into_response())
}

#[derive(Deserialize)]
struct ReportQuery {
    days: Option<String>,
}

async fn analytics(
    LoggedIn(app): LoggedIn,
    Query(input): Query<ReportQuery>,
) -> Result<Html<String>, AppError> {
    let days = input
        .days
        .as_deref()
        .unwrap_or("30")
        .parse::<u32>()
        .ok()
        .filter(|n| (1..=3650).contains(n))
        .ok_or_else(|| AppError::query("days", "Must be an integer between 1 and 3650"))?;
    let report = app.run(move |db| db.report(days)).await?;
    render(
        "analytics.html",
        context! {
            authenticated => true, user => &app.config.web_username, days, report,
        },
    )
}

async fn update(app: App, id: &str, mut patch: Value) -> Result<bool, AppError> {
    patch["identity"] = json!("human");
    let post_id = id.to_owned();
    app.run(move |db| Ok(db.update(&post_id, patch)?.is_some()))
        .await
}

#[derive(Deserialize)]
struct EditForm {
    title: String,
    summary: String,
    #[serde(default)]
    tags: String,
    body: String,
}

async fn edit(
    LoggedIn(app): LoggedIn,
    Path(id): Path<String>,
    Form(input): Form<EditForm>,
) -> Result<Response, AppError> {
    let patch = json!({
        "title": input.title,
        "summary": input.summary,
        "tags": split_tags(&input.tags),
        "body": input.body,
    });
    if !update(app, &id, patch).await? {
        return missing(&id);
    }
    Ok(found(&format!("/posts/{id}")))
}

fn optional(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

#[derive(Deserialize)]
struct NoteForm {
    #[serde(default)]
    annotation: String,
}

async fn annotate(
    LoggedIn(app): LoggedIn,
    Path(id): Path<String>,
    Form(input): Form<NoteForm>,
) -> Result<Response, AppError> {
    update(
        app,
        &id,
        json!({"human_annotation": optional(&input.annotation)}),
    )
    .await?;
    Ok(found(&format!("/posts/{id}")))
}

#[derive(Deserialize)]
struct StatusForm {
    status: Option<String>,
    #[serde(default)]
    superseded_by: String,
}

async fn status(
    LoggedIn(app): LoggedIn,
    Path(id): Path<String>,
    Form(input): Form<StatusForm>,
) -> Result<Response, AppError> {
    update(
        app,
        &id,
        json!({
            "status": input.status.as_deref().unwrap_or("active"),
            "superseded_by": optional(&input.superseded_by),
        }),
    )
    .await?;
    Ok(found(&format!("/posts/{id}")))
}

async fn delete(LoggedIn(app): LoggedIn, Path(id): Path<String>) -> Result<Response, AppError> {
    app.run(move |db| db.delete(&id)).await?;
    Ok(found("/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        analytics::report,
        model::{Event, Post, UpdateRecord},
    };

    #[test]
    fn signed_sessions_expire_and_reject_bad_signatures_and_users() {
        let token = sign_session("secret", "alice", 100);
        assert!(verify_session(&token, "secret", "alice", 100));
        assert!(!verify_session(&token, "secret", "alice", 99));
        assert!(!verify_session(
            &token,
            "secret",
            "alice",
            101 + SESSION_SECONDS
        ));
        assert!(!verify_session(&token, "secret", "bob", 101));
        assert!(!verify_session(&token, "other", "alice", 101));
        assert!(!verify_session(
            &token.replacen("100.", "101.", 1),
            "secret",
            "alice",
            101
        ));
        assert!(!verify_session("100.bad", "secret", "alice", 101));
    }

    #[test]
    fn pagination_carries_sort_and_encodes_input_once() {
        let (updated, created, prefix) = query_links("a&b", &split_tags("foo, , bar"), true, false);
        assert_eq!(updated, "?q=a%26b&tags=foo%2Cbar&tag_mode=all");
        assert_eq!(created, format!("{updated}&sort=created"));
        assert_eq!(prefix, format!("{created}&"));
        assert_eq!(query_links("", &[], false, true).2, "?");
    }

    fn html(name: &str, data: minijinja::Value) -> String {
        TEMPLATES.get_template(name).unwrap().render(data).unwrap()
    }

    #[test]
    fn templates_escape_user_content_and_render_dates_history_and_tag_links() {
        let now = "2026-03-05T12:01:02Z".parse().unwrap();
        let post = Post {
            id: "abc".into(),
            title: "<unsafe>".into(),
            body: "</textarea><unsafe>".into(),
            tags: vec!["a&b".into()],
            created_at: now,
            updated_at: Some(now),
            update_history: vec![UpdateRecord {
                identity: "human".into(),
                changes: "body".into(),
                prior: json!({"body":"<unsafe>"}),
                timestamp: now,
            }],
            ..Post::default()
        };
        let index = html(
            "posts_list.html",
            context! {
                posts => [&post], total => 26, per_page => 25, page => 1,
                pages => [1,2], total_pages => 2, filter_qs => "?sort=created&",
                file_size => 4096,
            },
        );
        assert!(index.contains("?sort=created&amp;page=2"));
        let detail = html(
            "post_detail.html",
            context!(post => &post, file_size => 100),
        );
        assert!(detail.contains("2026-03-05 12:01 UTC"));
        assert!(detail.contains("previous value"));
        let read = Event {
            event: "memory_access".into(),
            post_id: Some(post.id.clone()),
            tags: post.tags.clone(),
            timestamp: now,
            ..Event::default()
        };
        let result = report(1, now, &[read], &[post]);
        let dashboard = html("analytics.html", context!(report => result, days => 1));
        assert!(dashboard.contains("2026-03-05"));
        for page in [index, detail, dashboard] {
            assert!(page.contains(r#"href="/?tags=a%26b""#));
            assert!(page.contains("&lt;unsafe&gt;"));
            assert!(!page.contains("<unsafe>"));
        }
        let login = html("login.html", context!(error => "<unsafe>"));
        let error = html("error.html", context!(message => "<unsafe>"));
        assert!(login.contains("&lt;unsafe&gt;"));
        assert!(error.contains("&lt;unsafe&gt;"));
    }
}
