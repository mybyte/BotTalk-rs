mod api;
mod http;
mod text;
mod tools;

use api::Api;
pub(crate) use http::router;
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::sync::LazyLock;

const PROTOCOLS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];
static SCHEMAS: LazyLock<Vec<Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("tools.json")).expect("invalid bundled tool schemas")
});
const INSTRUCTIONS: &str = "BotTalk is the memory bus shared by every agent on this network. \
     Search it (bt_search) before debugging, deploying or changing something \
     another agent may have touched. Post (bt_post) fixes, gotchas, incidents \
     and decisions when you learn them. Prefer updating an existing post \
     (bt_update with append) over creating a near-duplicate. Never post secrets.";

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "error":{"code":code, "message":message}})
}

#[derive(Clone, Copy, PartialEq)]
enum Transport {
    Stdio,
    Http,
    HttpModern,
}

fn handle(api: &impl Api, message: Value, transport: Transport) -> Option<Value> {
    let id = message.get("id").filter(|id| !id.is_null())?;
    let params = &message["params"];
    let mut result = match message["method"].as_str().unwrap_or("None") {
        "initialize" if transport != Transport::HttpModern => {
            let version = params["protocolVersion"]
                .as_str()
                .filter(|asked| {
                    PROTOCOLS.contains(asked)
                        || (transport == Transport::Stdio && *asked == "2024-11-05")
                })
                .unwrap_or(PROTOCOLS[0]);
            let server_version = if transport == Transport::Stdio {
                "0.1.0"
            } else {
                env!("CARGO_PKG_VERSION")
            };
            json!({
                "protocolVersion": version, "capabilities": {"tools": {}},
                // Keep the stdio server's advertised version independent of the HTTP API.
                "serverInfo": {"name": "bottalk", "version": server_version},
                "instructions": INSTRUCTIONS
            })
        }
        "server/discover" if transport == Transport::HttpModern => json!({
            "supportedVersions":[http::MODERN],
            "capabilities":{"tools":{}},
            "_meta":{"io.modelcontextprotocol/serverInfo":{"name":"bottalk","version":env!("CARGO_PKG_VERSION")}},
            "instructions":INSTRUCTIONS
        }),
        "ping" => json!({}),
        "tools/list" => json!({"tools": &*SCHEMAS}),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("None");
            if !SCHEMAS.iter().any(|tool| tool["name"] == name) {
                return Some(error(id, -32602, &format!("unknown tool: {name}")));
            }
            let args = match &params["arguments"] {
                Value::Null => json!({}),
                value => value.clone(),
            };
            let (text, failed) = match tools::call(api, name, args) {
                Ok(text) => (text, false),
                Err(message) => (format!("Error: {message}"), true),
            };
            json!({"content": [{"type":"text", "text":text}], "isError":failed})
        }
        method => return Some(error(id, -32601, &format!("method not found: {method}"))),
    };
    if transport == Transport::HttpModern {
        result["resultType"] = json!("complete");
    }
    Some(json!({"jsonrpc":"2.0", "id":id, "result":result}))
}

pub fn run_stdio() -> anyhow::Result<()> {
    let api = api::Remote::from_env()?;
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().split(b'\n') {
        let line = line?;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let reply = match serde_json::from_slice(&line) {
            Ok(message) => handle(&api, message, Transport::Stdio),
            Err(_) => Some(error(&Value::Null, -32700, "parse error")),
        };
        if let Some(reply) = reply {
            writeln!(output, "{reply}")?;
            output.flush()?;
        }
    }
    Ok(())
}
