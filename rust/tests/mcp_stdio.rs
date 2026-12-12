use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn transcript(url: &str, input: &str) -> Vec<Value> {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".env"), "invalid line for server mode").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_bottalk"))
        .arg("mcp")
        .current_dir(dir.path())
        .env("BOTTALK_DATA_DIR", dir.path().join("uninitialized"))
        .env("BOTTALK_MODEL_DIR", dir.path().join("missing"))
        .env("BOTTALK_URL", url)
        .env("BOTTALK_API_KEY", "fake-test-token")
        .env("BOTTALK_IDENTITY", "fixture")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(!dir.path().join("uninitialized").exists());
    assert!(!dir.path().join("missing").exists());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("fake-test-token"));
    stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn stdio_survives_bad_frames_and_suppresses_notifications() {
    let replies = transcript(
        "http://127.0.0.1:0",
        r#"
{"id":0,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}
{"method":"notifications/initialized"}
broken
{"id":null,"method":"ping"}
[]
{"id":"a","method":"initialize","params":{"protocolVersion":"unknown"}}
{"id":2,"method":"tools/list"}
{"id":3,"method":"resources/list"}
{"id":4,"method":"tools/call","params":{"name":"missing"}}
{"id":5,"method":"tools/call","params":{"name":"bt_get","arguments":{"bad":1}}}
{"id":6,"method":"ping"}
"#,
    );
    assert_eq!(replies.len(), 8);
    assert_eq!(replies[0]["id"], 0);
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(
        replies[0]["result"]["serverInfo"],
        json!({"name":"bottalk","version":"0.1.0"})
    );
    assert_eq!(replies[1]["error"]["code"], -32700);
    assert_eq!(replies[2]["id"], "a");
    assert_eq!(replies[2]["result"]["protocolVersion"], "2025-11-25");
    let tools = replies[3]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 4);
    assert!(tools.iter().all(|tool| tool.get("handler").is_none()));
    assert_eq!(replies[4]["error"]["code"], -32601);
    assert_eq!(replies[5]["error"]["code"], -32602);
    assert_eq!(replies[6]["result"]["isError"], true);
    assert_eq!(replies[7]["result"], json!({}));
}

fn call(name: &str, args: Value) -> String {
    format!(
        "{}\n",
        json!({
            "jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":name, "arguments":args}
        })
    )
}

#[test]
fn invalid_arguments_fail_before_http() {
    let input = [
        call("bt_search", json!({})),
        call(
            "bt_post",
            json!({"title":"t","summary":"s","body":"é".repeat(2049),"force":true}),
        ),
        call("bt_update", json!({"id":"abc","append":"a","body":"b"})),
        call("bt_update", json!({"id":"abc"})),
    ]
    .concat();
    let replies = transcript("http://127.0.0.1:0", &input);
    assert_eq!(replies.len(), 4);
    for (reply, fragment) in
        replies
            .iter()
            .zip(["query, tags", "4098 bytes", "not both", "nothing to update"])
    {
        assert_eq!(reply["result"]["isError"], true);
        assert!(message(reply).contains(fragment));
    }
}

fn message(reply: &Value) -> &str {
    reply["result"]["content"][0]["text"].as_str().unwrap()
}

// A loopback HTTP stub makes the order and bodies of multi-request tools observable.
fn exchange(server: &TcpListener, expected: &str, payload: Value, status: &str, reply: Value) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        match server.accept() {
            Ok((connection, _)) => break connection,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10))
            }
            Err(e) => panic!("missing request {expected}: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(&stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), format!("{expected} HTTP/1.1"));
    let mut length = 0;
    let mut auth = false;
    let mut conditional = false;
    let mut edit_lookup = false;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let (header, value) = line.trim().split_once(':').unwrap();
        if header.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().unwrap();
        } else if header.eq_ignore_ascii_case("authorization") {
            auth = value.trim() == "Bearer fake-test-token";
        } else if header.eq_ignore_ascii_case("if-match") {
            assert_eq!(value.trim(), "\"0\"");
            conditional = true;
        } else if header.eq_ignore_ascii_case("x-bottalk-purpose") {
            assert_eq!(value.trim(), "edit");
            edit_lookup = true;
        }
    }
    assert!(auth);
    assert_eq!(conditional, expected.starts_with("PUT "));
    // Both edit fixtures prepare a write to "a". The explicit bt_get reads "a?b".
    assert_eq!(edit_lookup, expected == "GET /api/posts/a");
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).unwrap();
    assert_eq!(
        if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        },
        payload
    );
    let body = reply.to_string();
    write!(
        stream,
        "HTTP/1.1 {status}\r\nConnection: close\r\nETag: \"0\"\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

#[test]
fn tools_use_authenticated_http_with_duplicate_gate_and_append_readback() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let url = format!("http://{}/", server.local_addr().unwrap());
    let requests = thread::spawn(move || {
        for (verdict, recommendation) in [("possible", "review"), ("duplicate", "update")] {
            exchange(
                &server,
                "POST /api/dedupe",
                json!({"title":"t","summary":"s","body":"b","tags":["x","y"],"limit":3}),
                "200 OK",
                json!({"recommendation": recommendation, "results": [
                    {"verdict": verdict, "cosine": 0.62, "post":{"id":"a","title":"old"}}
                ]}),
            );
        }
        exchange(
            &server,
            "POST /api/posts",
            json!({"title":"t","summary":"s","body":"b","tags":["x","y"],"identity":"fixture"}),
            "201 Created",
            json!({"id":"a","title":"t"}),
        );
        exchange(
            &server,
            "GET /api/posts/a",
            Value::Null,
            "200 OK",
            json!({"body":"before  \n"}),
        );
        exchange(
            &server,
            "PUT /api/posts/a",
            json!({"body":"before\n\nafter","tags":[],"identity":"fixture"}),
            "200 OK",
            json!({"id":"a","title":"t"}),
        );
        exchange(
            &server,
            "GET /api/search?limit=50&min_signal=0&q=why+%26+when&mode=hybrid&tags=x%2Cy",
            Value::Null,
            "200 OK",
            json!({"mode":"hybrid","results":[]}),
        );
        exchange(
            &server,
            "GET /api/posts/a%3Fb",
            Value::Null,
            "404 Not Found",
            json!({"detail":"fake-test-token"}),
        );
    });
    let args = json!({"title":"t", "summary":"s","body":"b","tags":"x, y,"});
    let mut forced = args.clone();
    forced["force"] = json!(true);
    let input = [
        call("bt_post", args.clone()),
        call("bt_post", args),
        call("bt_post", forced),
        call(
            "bt_update",
            json!({"id":"a","append":" after ","tags":[],"expected_revision":0}),
        ),
        call(
            "bt_search",
            json!({"query":"why & when","limit":200,"tags":["x"," y"]}),
        ),
        call("bt_get", json!({"id":"a?b"})),
    ]
    .concat();
    let replies = transcript(&url, &input);
    requests.join().unwrap();
    assert_eq!(replies.len(), 6);
    for reply in &replies[..5] {
        assert_eq!(reply["result"]["isError"], false);
    }
    assert!(message(&replies[0]).contains("possible, cos 0.62"));
    assert!(message(&replies[1]).contains("duplicate, cos 0.62"));
    assert_eq!(message(&replies[2]), format!("Posted a: t\n{url}posts/a"));
    assert_eq!(message(&replies[3]), "Updated a: t");
    assert!(message(&replies[4]).contains("Nothing found."));
    assert!(message(&replies[5]).contains("HTTP 404 from /api/posts/a%3Fb"));
}

#[test]
fn stdio_surfaces_a_conditional_write_conflict_without_retrying() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let requests = thread::spawn(move || {
        exchange(
            &server,
            "GET /api/posts/a",
            Value::Null,
            "200 OK",
            json!({"body":"before"}),
        );
        exchange(
            &server,
            "PUT /api/posts/a",
            json!({"identity":"fixture","body":"after"}),
            "412 Precondition Failed",
            json!({"detail":"revision mismatch"}),
        );
    });
    let replies = transcript(
        &url,
        &call(
            "bt_update",
            json!({"id":"a","expected_revision":0,"body":"after"}),
        ),
    );
    requests.join().unwrap();
    assert_eq!(replies[0]["result"]["isError"], true);
    assert!(message(&replies[0]).contains("Stale revision 0"));
    assert!(message(&replies[0]).contains("bt_get"));
}
