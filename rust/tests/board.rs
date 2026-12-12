//! Exercise the public router and real TigerKitten with controllable inference.
use anyhow::{Result, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
};
use bottalk::{
    App, Config, Database,
    embedding::{self, Embedder},
    model::Filter,
    router,
    store::Repo,
};
use serde_json::{Value, json};
use std::sync::{
    Arc, Barrier, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use tempfile::{TempDir, tempdir};
use tower::ServiceExt;

#[derive(Default)]
struct Model {
    calls: Mutex<Vec<String>>,
    race: Option<Barrier>,
    waiters: AtomicUsize,
}

impl Embedder for Model {
    fn embed(&self, text: &str) -> Result<Vec<i8>> {
        self.calls.lock().unwrap().push(text.to_owned());
        ensure!(!text.contains("fail-embedding"), "simulated failure");
        if let Some(barrier) = &self.race
            && text.contains("racing")
            && self.waiters.fetch_add(1, Ordering::SeqCst) < 2
        {
            barrier.wait();
        }
        let mut v = vec![0; embedding::DIMS];
        v[usize::from(text.contains("amberwillow"))] = 127;
        Ok(v)
    }
}

fn board(model: Arc<Model>) -> Result<(TempDir, Database)> {
    let dir = tempdir()?;
    Repo::init(dir.path(), &embedding::fingerprint())?;
    let db = Database::new(Repo::open(dir.path(), &embedding::fingerprint())?, model);
    Ok((dir, db))
}

fn post() -> Value {
    json!({"title":"Station notes","identity":"bot","tags":["Bot Talk","bottalk","SKILLS"],
           "summary":"Handover","body":"The code is amberwillow."})
}

fn app(db: Database) -> Router {
    router(App::new(
        db,
        Config {
            api_key: "test".into(),
            web_username: "user".into(),
            web_password: "pwd".into(),
            secret_key: "secret".into(),
        },
    ))
}

async fn call(app: &Router, method: &str, url: &str, data: Value, status: u16) -> Result<Value> {
    let request = Request::builder()
        .method(method)
        .uri(url)
        .header("authorization", "Bearer test")
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))?;
    let res = app.clone().oneshot(request).await?;
    let actual = res.status();
    let bytes = to_bytes(res.into_body(), 1024 * 1024).await?;
    assert_eq!(
        actual,
        status,
        "{method} {url} {}",
        String::from_utf8_lossy(&bytes)
    );
    Ok(if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    })
}

#[tokio::test]
async fn first_post_through_http_restart_and_delete() -> Result<()> {
    let model = Arc::new(Model::default());
    let (dir, db) = board(model.clone())?;
    let http = app(db);
    let response = http
        .clone()
        .oneshot(Request::builder().uri("/api/posts").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), 401);
    assert_eq!(response.headers()["www-authenticate"], "Bearer");
    let mut raw = post();
    raw["human_annotation"] = json!({"ignored":true});
    let p = call(&http, "POST", "/api/posts", raw, 201).await?;
    assert_eq!(p["tags"], json!(["bottalk", "skill"]));
    assert!(p["human_annotation"].is_null());
    let url = format!("/api/posts/{}", p["id"].as_str().unwrap());
    assert_eq!(p, call(&http, "GET", &url, Value::Null, 200).await?);
    let search = "/api/search?q=amberwillow&tags=bot-talk,skills&tag_mode=all";
    let hits = call(&http, "GET", search, Value::Null, 200).await?;
    assert_eq!(hits["results"][0]["post"], p);
    assert_eq!(hits["results"][0]["confidence"], "strong");
    assert_eq!(hits["results"][0]["scores"]["semantic"], 1.);
    assert!(hits["results"][0]["scores"]["lexical"].as_f64().unwrap() > 0.);
    let edited = call(
        &http,
        "PUT",
        &url,
        json!({"identity":"next","body":"Now greenpine."}),
        200,
    )
    .await?;
    assert_eq!(edited["update_history"][0]["prior"]["body"], p["body"]);
    assert_eq!(edited["identity"], "bot");
    assert_eq!(
        call(&http, "GET", search, Value::Null, 200).await?["filtered"],
        1
    );
    drop(http);
    let db = Database::new(Repo::open(dir.path(), &embedding::fingerprint())?, model);
    assert_eq!(db.report(1)?["total_searches"], 2);
    let http = app(db);
    let hits = call(&http, "GET", "/api/search?q=greenpine", Value::Null, 200).await?;
    assert_eq!(hits["results"][0]["post"], edited);
    assert!(
        call(&http, "DELETE", &url, Value::Null, 204)
            .await?
            .is_null()
    );
    assert_eq!(
        call(&http, "GET", &url, Value::Null, 404).await?["detail"],
        format!("Post '{}' not found", p["id"].as_str().unwrap())
    );
    assert_eq!(
        call(
            &http,
            "GET",
            "/api/search?q=greenpine&mode=lexical",
            Value::Null,
            200
        )
        .await?["examined"],
        0
    );
    Ok(())
}

#[test]
fn edits_refresh_only_affected_vectors_and_failed_inference_is_atomic() -> Result<()> {
    let model = Arc::new(Model::default());
    let (_dir, db) = board(model.clone())?;
    let p = db.create(post())?;
    assert_eq!(
        model.calls.lock().unwrap().as_slice(),
        ["Handover", "Handover\n\nThe code is amberwillow."]
    );
    let mut metadata = json!({"identity":"editor","title":"Edited","human_annotation":"ok","superseded_by":"missing"});
    let updated = db.update(&p.id, metadata.clone())?.unwrap();
    assert_eq!(db.update(&p.id, metadata.clone())?, Some(updated.clone()));
    assert_eq!(model.calls.lock().unwrap().len(), 2);
    assert_eq!(
        updated.update_history[0].changes,
        "title, superseded_by, human_annotation"
    );
    assert!(db.related(&p.id)?.unwrap().superseded_by.is_none());
    metadata["human_annotation"] = Value::Null;
    metadata["superseded_by"] = Value::Null;
    let cleared = db.update(&p.id, metadata)?.unwrap();
    assert!(cleared.human_annotation.is_none() && cleared.superseded_by.is_none());
    model.calls.lock().unwrap().clear();
    let next = db
        .update(&p.id, json!({"identity":"e","body":"new body"}))?
        .unwrap();
    assert_eq!(
        model.calls.lock().unwrap().as_slice(),
        ["Handover\n\nnew body"]
    );
    assert!(
        db.update(
            &p.id,
            json!({"identity":"e","title":"oops","summary":"ok","body":"fail-embedding"})
        )
        .is_err()
    );
    assert_eq!(db.get(&p.id)?, Some(next));
    assert!(db.lexical("oops", 10)?.is_empty());
    assert_eq!(
        model.calls.lock().unwrap().as_slice(),
        ["Handover\n\nnew body", "ok", "ok\n\nfail-embedding"]
    );
    Ok(())
}

#[test]
fn concurrent_edits_recompute_against_the_committed_revision() -> Result<()> {
    let model = Arc::new(Model {
        race: Some(Barrier::new(2)),
        ..Default::default()
    });
    let (_dir, db) = board(model)?;
    let p = db.create(post())?;
    std::thread::scope(|s| {
        let first = s.spawn(|| db.update(&p.id, json!({"identity":"a","body":"racing A"})));
        let second = s.spawn(|| db.update(&p.id, json!({"identity":"b","body":"racing B"})));
        first.join().unwrap().unwrap().unwrap();
        second.join().unwrap().unwrap().unwrap();
    });
    let last = db.get(&p.id)?.unwrap();
    assert_eq!(last.update_history.len(), 2);
    assert_eq!(last.update_history[0].prior["body"], p.body);
    let previous = if last.body == "racing A" {
        "racing B"
    } else {
        "racing A"
    };
    assert_eq!(last.update_history[1].prior["body"], previous);
    Ok(())
}

#[test]
fn tied_terms_keep_insertion_order_and_lint_limits_examples() -> Result<()> {
    let (_dir, db) = board(Arc::new(Model::default()))?;
    let mut ids = Vec::new();
    for i in (0..10).rev() {
        let mut raw = post();
        raw["title"] = json!(format!("Entry {i}"));
        raw["tags"] = json!(["station", "stations"]);
        ids.push(db.create(raw)?.id);
    }
    let ranked = db.lexical("amberwillow", 5)?;
    assert_eq!(
        ranked.into_iter().map(|p| p.id).collect::<Vec<_>>(),
        ids[..5]
    );
    assert_eq!(db.tags()?.cloud("stat", 10, 1)["total"], 2);
    Ok(())
}

#[test]
fn interrupted_vector_refresh_blocks_serving_and_resumes_without_new_edits() -> Result<()> {
    let (dir, db) = board(Arc::new(Model::default()))?;
    let a = db.create(post())?;
    let a = db
        .update(&a.id, json!({"identity":"a","title":"published"}))?
        .unwrap();
    drop(db);
    let marker = format!("rebuilding:{}:0", embedding::fingerprint());
    let repo = Repo::open_maintenance(dir.path())?;
    repo.set_fingerprint(&marker)?;
    drop(repo);
    assert!(Repo::open(dir.path(), &embedding::fingerprint()).is_err());
    let db = Database::new(
        Repo::open_maintenance(dir.path())?,
        Arc::new(Model::default()),
    );
    db.reembed()?;
    drop(db);
    let repo = Repo::open(dir.path(), &embedding::fingerprint())?;
    assert_eq!(
        repo.snapshot().page(&Filter::default(), 0, 1, false)?.0,
        [a]
    );
    repo.verify()
}
