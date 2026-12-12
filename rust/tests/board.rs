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

fn state(db: Database) -> App {
    App::new(
        db,
        Config {
            api_key: "test".into(),
            web_username: "user".into(),
            web_password: "pwd".into(),
            secret_key: "secret".into(),
        },
    )
}

fn app(db: Database) -> Router {
    router(state(db))
}

async fn mcp_request(
    http: &Router,
    body: impl Into<Body>,
    headers: &[(&str, &str)],
    expected: u16,
) -> Result<Value> {
    let mut req = Request::post("/mcp")
        .header("authorization", "Bearer test")
        .header("content-type", "application/json");
    for &(k, v) in headers {
        req = req.header(k, v);
    }
    let response = http.clone().oneshot(req.body(body.into())?).await?;
    assert_eq!(response.status(), expected);
    assert!(
        !response
            .headers()
            .contains_key("access-control-allow-origin")
    );
    assert!(!response.headers().contains_key("mcp-session-id"));
    if expected == 200 {
        assert_eq!(response.headers()["content-type"], "application/json");
    }
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    Ok(if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    })
}

#[tokio::test]
async fn mcp_auth_origin_and_json_rpc_boundaries() -> Result<()> {
    let (_dir, db) = board(Arc::new(Model::default()))?;
    let http = app(db);
    for method in ["GET", "DELETE"] {
        let response = http
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/mcp")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), 405);
        assert_eq!(response.headers()["allow"], "POST");
    }
    for key in ["", "Bearer wrong"] {
        let request = Request::post("/mcp")
            .header("authorization", key)
            .header("cookie", "session=web")
            .body(Body::empty())?;
        let response = http.clone().oneshot(request).await?;
        assert_eq!(response.status(), 401);
        assert_eq!(response.headers()["www-authenticate"], "Bearer");
    }
    let ping = r#"{"jsonrpc":"2.0","id":0,"method":"ping"}"#;
    let ok = mcp_request(
        &http,
        ping,
        &[
            ("host", "localhost:8080"),
            ("origin", "http://localhost:8080"),
        ],
        200,
    )
    .await?;
    assert_eq!(ok, json!({"jsonrpc":"2.0","id":0,"result":{}}));
    for origin in [
        "null",
        "http://localhost:8081",
        "http://localhost:8080/",
        "https://untrusted.invalid",
    ] {
        mcp_request(
            &http,
            ping,
            &[("host", "localhost:8080"), ("origin", origin)],
            403,
        )
        .await?;
    }
    mcp_request(
        &http,
        ping,
        &[
            ("host", "untrusted.invalid"),
            ("origin", "http://untrusted.invalid"),
        ],
        403,
    )
    .await?;
    mcp_request(&http, ping, &[("accept", "text/event-stream")], 406).await?;
    mcp_request(&http, "a".repeat(132_000), &[], 413).await?;
    assert_eq!(
        mcp_request(&http, "{", &[], 400).await?["error"]["code"],
        -32700
    );
    for malformed in [
        "[]",
        r#"{"id":2,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
    ] {
        assert_eq!(
            mcp_request(&http, malformed, &[], 400).await?["error"]["code"],
            -32600
        );
    }
    assert_eq!(
        mcp_request(&http, ping, &[("mcp-protocol-version", "unknown")], 400).await?["error"]["code"],
        -32022
    );
    let no_id = json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"bt_post","arguments":post()}});
    assert_eq!(
        mcp_request(&http, no_id.to_string(), &[], 202).await?,
        Value::Null
    );
    assert_eq!(
        call(&http, "GET", "/api/stats", Value::Null, 200).await?["documents"],
        0
    );
    Ok(())
}

#[tokio::test]
async fn mcp_uses_the_same_store_without_an_outbound_request() -> Result<()> {
    let model = Arc::new(Model::default());
    let (_dir, db) = board(model.clone())?;
    let app = state(db);
    assert!(
        app.clone()
            .with_public_url("https://name:pw@example.org/path")
            .is_err()
    );
    let http = router(app.with_public_url("https://board.example/")?);
    let headers = [
        ("origin", "https://board.example"),
        ("x-bottalk-identity", "agent-a"),
        ("x-bottalk-session", "test-7"),
    ];
    let params = |name: &str, args: Value| {
        json!({"jsonrpc":"2.0","id":"r","method":"tools/call","params":{"name":name,"arguments":args}}).to_string()
    };
    let data =
        json!({"title":"Station notes","summary":"Handover","body":"amberwillow","tags":["logs"]});
    let reply = mcp_request(&http, params("bt_post", data.clone()), &headers, 200).await?;
    assert_eq!(reply["id"], "r");
    let page = call(&http, "GET", "/api/posts", Value::Null, 200).await?;
    let post = &page["posts"][0];
    assert_eq!(post["identity"], "agent-a");
    let id = post["id"].as_str().unwrap();
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .ends_with(&format!("https://board.example/posts/{id}"))
    );
    let dedupe = mcp_request(&http, params("bt_post", data), &headers, 200).await?;
    assert!(
        dedupe["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("Not posted:")
    );
    let missing = mcp_request(
        &http,
        params("bt_get", json!({"id":"missing"})),
        &headers,
        200,
    )
    .await?;
    assert_eq!(missing["result"]["isError"], true);
    let failed = mcp_request(
        &http,
        params("bt_search", json!({"query":"fail-embedding"})),
        &headers,
        200,
    )
    .await?;
    assert_eq!(failed["result"]["isError"], true);
    assert!(!failed.to_string().contains("simulated failure"));
    let read = mcp_request(&http, params("bt_get", json!({"id":id})), &headers, 200).await?;
    assert!(read.to_string().contains("amberwillow"));
    assert_eq!(
        call(&http, "GET", "/api/analytics", Value::Null, 200).await?["total_accesses"],
        1
    );
    Ok(())
}

#[tokio::test]
async fn only_explicit_reads_count_as_post_views() -> Result<()> {
    let (_dir, db) = board(Arc::new(Model::default()))?;
    let p = db.create(post())?;
    let path = format!("/api/posts/{}", p.id);
    let http = app(db);
    let analytics = || call(&http, "GET", "/api/analytics", Value::Null, 200);
    let lookup = || Request::get(&path).header("x-bottalk-purpose", "edit");
    let unauthorized = http.clone().oneshot(lookup().body(Body::empty())?).await?;
    assert_eq!(unauthorized.status(), 401);
    let response = http
        .clone()
        .oneshot(
            lookup()
                .header("authorization", "Bearer test")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["etag"], "\"0\"");
    assert_eq!(
        serde_json::from_slice::<Value>(&to_bytes(response.into_body(), 1024 * 1024).await?)?,
        json!(p)
    );
    for suffix in ["/annotation", "/related"] {
        call(&http, "GET", &format!("{path}{suffix}"), Value::Null, 200).await?;
    }
    let error = call(&http, "GET", "/api/posts/missing", Value::Null, 404).await?;
    let read = |id: &str| {
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"bt_get","arguments":{"id":id}}})
        .to_string()
    };
    let failed = mcp_request(&http, read("missing"), &[], 200).await?;
    assert_eq!(failed["result"]["isError"], true);
    assert_eq!(
        failed["result"]["content"][0]["text"],
        format!("Error: {}", error["detail"].as_str().unwrap())
    );
    assert_eq!(analytics().await?["total_accesses"], 0);

    call(&http, "GET", &path, Value::Null, 200).await?;
    assert_eq!(analytics().await?["total_accesses"], 1);
    // The edit marker applies only to REST lookups. A bt_get is always a read.
    let result = mcp_request(&http, read(&p.id), &[("x-bottalk-purpose", "edit")], 200).await?;
    assert_eq!(result["result"]["isError"], false);
    assert_eq!(analytics().await?["total_accesses"], 2);
    Ok(())
}

#[tokio::test]
async fn overlapping_mcp_appends_reject_the_stale_edit_until_the_client_rereads() -> Result<()> {
    let (_dir, db) = board(Arc::new(Model {
        race: Some(Barrier::new(2)),
        ..Default::default()
    }))?;
    let p = db.create(post())?;
    let http = app(db);
    let append = |text: &str, revision: usize| {
        let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"bt_update","arguments":{"id":p.id,"append":text,"expected_revision":revision}}});
        mcp_request(&http, body.to_string(), &[], 200)
    };
    let (a, b) = tokio::try_join!(append("racing A", 0), append("racing B", 0))?;
    let (winner, loser, saved, retry) = if a["result"]["isError"] == false {
        (&a, &b, "racing A", "racing B")
    } else {
        (&b, &a, "racing B", "racing A")
    };
    assert_eq!(winner["result"]["isError"], false);
    assert_eq!(loser["result"]["isError"], true);
    let message = loser["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        message.contains("Stale revision 0")
            && message.contains("bt_get")
            && message.contains("expected_revision")
    );
    let read = json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"bt_get","arguments":{"id":p.id}}});
    let before = mcp_request(&http, read.to_string(), &[], 200).await?;
    let text = before["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("revision: 1") && text.contains(saved) && !text.contains(retry));
    assert_eq!(append(retry, 0).await?["result"]["isError"], true);
    let oversized = append(&"✓".repeat(1360), 1).await?;
    assert_eq!(oversized["result"]["isError"], true);
    assert!(oversized.to_string().contains("4096"));
    assert_eq!(append(retry, 1).await?["result"]["isError"], false);
    let post = call(
        &http,
        "GET",
        &format!("/api/posts/{}", p.id),
        Value::Null,
        200,
    )
    .await?;
    assert_eq!(post["update_history"].as_array().unwrap().len(), 2);
    assert_eq!(post["body"], format!("{}\n\n{saved}\n\n{retry}", p.body));
    assert_eq!(
        post["update_history"][1]["prior"]["body"],
        format!("{}\n\n{saved}", p.body)
    );
    Ok(())
}

#[tokio::test]
async fn modern_mcp_checks_mirrored_fields_before_tool_calls() -> Result<()> {
    let (_dir, db) = board(Arc::new(Model::default()))?;
    let http = app(db);
    let version = "2026-07-28";
    let meta = json!({"io.modelcontextprotocol/protocolVersion":version,
        "io.modelcontextprotocol/clientInfo":{"name":"test","version":"1"},
        "io.modelcontextprotocol/clientCapabilities":{}});
    let mut msg =
        json!({"jsonrpc":"2.0","id":22,"method":"server/discover","params":{"_meta":meta}});
    let header = ("Mcp-Protocol-Version", version);
    let result = mcp_request(
        &http,
        msg.to_string(),
        &[header, ("Mcp-Method", "server/discover")],
        200,
    )
    .await?;
    assert_eq!(result["result"]["supportedVersions"][0], version);
    assert_eq!(result["result"]["resultType"], "complete");
    msg["method"] = json!("tools/call");
    msg["params"]["name"] = json!("bt_post");
    msg["params"]["arguments"] = json!({"title":"One","summary":"Two","body":"Three","force":true});
    for headers in [
        vec![header],
        vec![header, ("Mcp-Method", "ping")],
        vec![header, ("Mcp-Method", "tools/call"), ("Mcp-Name", "bt_get")],
    ] {
        assert_eq!(
            mcp_request(&http, msg.to_string(), &headers, 400).await?["error"]["code"],
            -32020
        );
    }
    assert_eq!(
        call(&http, "GET", "/api/stats", Value::Null, 200).await?["documents"],
        0
    );
    let headers = [
        header,
        ("Mcp-Method", "tools/call"),
        ("Mcp-Name", "bt_post"),
    ];
    let result = mcp_request(&http, msg.to_string(), &headers, 200).await?;
    assert_eq!(result["result"]["isError"], false);
    assert_eq!(result["result"]["resultType"], "complete");
    assert_eq!(
        call(&http, "GET", "/api/stats", Value::Null, 200).await?["documents"],
        1
    );
    Ok(())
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
