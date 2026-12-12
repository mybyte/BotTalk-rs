//! Stateless Streamable HTTP. Every call goes to the same Database as REST.
//! No server-initiated events, so the GET/DELETE fallback is 405.
use super::{PROTOCOLS, Transport, api::Local, error, handle};
use crate::{App, AppError, api};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

pub(super) const MODERN: &str = "2026-07-28";
const VERSION: &str = "mcp-protocol-version";

pub(crate) fn router(app: &App) -> Router<App> {
    let endpoint =
        post(receive).route_layer(middleware::from_fn_with_state(app.clone(), api::authorize));
    Router::new()
        .route("/mcp", endpoint)
        .layer(DefaultBodyLimit::max(128 * 1024))
        .route_layer(middleware::from_fn_with_state(app.clone(), check_origin))
}

async fn check_origin(State(app): State<App>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    if let Some(origin) = headers.get(header::ORIGIN) {
        let trusted = origin.to_str().ok().is_some_and(|origin| {
            if let Some(public) = app.public_url.as_deref() {
                return origin == public;
            }
            // Matching an arbitrary Host is unsafe in the presence of DNS rebinding.
            let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else {
                return false;
            };
            let Ok(url) = reqwest::Url::parse(origin) else {
                return false;
            };
            matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
                && origin == url.origin().ascii_serialization()
                && origin.strip_prefix("http://") == Some(host)
        });
        if !trusted || headers.get_all(header::ORIGIN).iter().count() != 1 {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    next.run(request).await
}

fn accepts_json(headers: &HeaderMap) -> bool {
    !headers.contains_key(header::ACCEPT)
        || headers
            .get_all(header::ACCEPT)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|media| {
                let mut parts = media.split(';');
                let mime = parts.next().unwrap().trim().to_ascii_lowercase();
                matches!(mime.as_str(), "application/json" | "application/*" | "*/*")
                    && !parts.any(|p| {
                        p.trim()
                            .strip_prefix("q=")
                            .is_some_and(|q| q.parse::<f32>().unwrap_or(0.0) <= 0.0)
                    })
            })
}

fn one<'a>(headers: &'a HeaderMap, key: &str) -> Option<&'a str> {
    let mut values = headers.get_all(key).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn name_matches(value: &str, name: &str) -> bool {
    if let Some(encoded) = value
        .strip_prefix("=?base64?")
        .and_then(|v| v.strip_suffix("?="))
    {
        STANDARD
            .decode(encoded)
            .is_ok_and(|bytes| bytes == name.as_bytes())
    } else {
        value == name
    }
}

fn protocol(headers: &HeaderMap, message: &Value) -> Result<Transport, Value> {
    let id = &message["id"];
    let version = one(headers, VERSION);
    let params = &message["params"];
    let meta = &params["_meta"];
    let body_version = meta.get("io.modelcontextprotocol/protocolVersion");
    let mismatch = || error(id, -32020, "MCP header mismatch");
    if (headers.contains_key(VERSION) && version.is_none())
        || body_version.is_some_and(|v| !v.is_string() || v.as_str() != version)
    {
        return Err(mismatch());
    }
    let transport = match version {
        None => Transport::Http,
        Some(v) if PROTOCOLS.contains(&v) => Transport::Http,
        Some(MODERN) => Transport::HttpModern,
        Some(v) => {
            let mut err = error(id, -32022, "Unsupported protocol version");
            let supported: Vec<_> = std::iter::once(MODERN)
                .chain(PROTOCOLS.iter().copied())
                .collect();
            err["error"]["data"] = json!({"supported":supported, "requested": v});
            return Err(err);
        }
    };
    // Older clients may omit either mirror. Gateways can still use any
    // supplied header for routing, so it must agree with the JSON body.
    let modern = transport == Transport::HttpModern;
    let method = message["method"].as_str();
    if (modern && body_version.is_none())
        || ((modern || headers.contains_key("mcp-method")) && one(headers, "mcp-method") != method)
    {
        return Err(mismatch());
    }
    let name = match method {
        Some("tools/call" | "prompts/get") => Some(&params["name"]),
        Some("resources/read") => Some(&params["uri"]),
        _ => None,
    };
    if let Some(name) = name {
        if (modern || headers.contains_key("mcp-name"))
            && !one(headers, "mcp-name")
                .zip(name.as_str())
                .is_some_and(|(v, n)| name_matches(v, n))
        {
            return Err(mismatch());
        }
    } else if headers.contains_key("mcp-name") {
        return Err(mismatch());
    }
    Ok(transport)
}

fn valid_id(id: &Value) -> bool {
    id.is_string() || id.is_i64() || id.is_u64()
}

async fn receive(
    State(app): State<App>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, AppError> {
    let bad = |v| Ok((StatusCode::BAD_REQUEST, Json(v)).into_response());
    if !accepts_json(&headers) {
        return Ok(StatusCode::NOT_ACCEPTABLE.into_response());
    }
    let message = match body {
        Ok(Json(v)) => v,
        Err(e)
            if e.status() == StatusCode::UNSUPPORTED_MEDIA_TYPE
                || e.status() == StatusCode::PAYLOAD_TOO_LARGE =>
        {
            return Ok(e.status().into_response());
        }
        Err(_) => return bad(error(&Value::Null, -32700, "Parse error")),
    };
    let invalid = || error(&Value::Null, -32600, "Invalid Request");
    if message["jsonrpc"] != "2.0" || message.get("id").is_some_and(|id| !valid_id(id)) {
        return bad(invalid());
    }
    let transport = match protocol(&headers, &message) {
        Ok(value) => value,
        Err(err) => return bad(err),
    };
    // Handshake-era clients can acknowledge a server request. BotTalk never
    // issues one. A notification without an id must never trigger a write.
    if message.get("result").is_some() || message.get("error").is_some() {
        return if transport == Transport::Http
            && message.get("id").is_some()
            && message.get("method").is_none()
            && (message.get("result").is_some() != message.get("error").is_some())
        {
            Ok(StatusCode::ACCEPTED.into_response())
        } else {
            bad(invalid())
        };
    }
    if !message["method"].is_string() || message.get("params").is_some_and(|v| !v.is_object()) {
        return bad(invalid());
    }
    if message.get("id").is_none() {
        return Ok(StatusCode::ACCEPTED.into_response());
    }
    let identity = if headers.contains_key("x-bottalk-identity") {
        let Some(value) = one(&headers, "x-bottalk-identity")
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 200)
        else {
            return bad(error(&message["id"], -32602, "Invalid X-BotTalk-Identity"));
        };
        value.to_owned()
    } else {
        "mcp".to_owned()
    };
    let session = api::session(&headers);
    let url = app.public_url.clone();
    let reply = app
        .run(move |db| {
            let local = Local {
                db,
                session,
                identity: &identity,
                base_url: url.as_deref().unwrap_or(""),
            };
            Ok(handle(&local, message, transport).expect("validated MCP request id"))
        })
        .await?;
    let status = if transport == Transport::HttpModern && reply["error"]["code"] == -32601 {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::OK
    };
    Ok((status, Json(reply)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_headers() -> [HeaderMap; 2] {
        let mut versioned = HeaderMap::new();
        versioned.insert(VERSION, "2025-11-25".parse().unwrap());
        [HeaderMap::new(), versioned]
    }

    #[test]
    fn legacy_mirrors_are_individually_optional() {
        let call = json!({"method":"tools/call","params":{"name":"bt_post"}});
        for mut headers in legacy_headers() {
            assert!(matches!(protocol(&headers, &call), Ok(Transport::Http)));
            headers.insert("mcp-method", "tools/call".parse().unwrap());
            assert!(matches!(protocol(&headers, &call), Ok(Transport::Http)));
            headers.insert("mcp-name", "bt_post".parse().unwrap());
            assert!(matches!(protocol(&headers, &call), Ok(Transport::Http)));
            headers.remove("mcp-method");
            assert!(matches!(protocol(&headers, &call), Ok(Transport::Http)));
        }
    }

    #[test]
    fn legacy_mirrors_must_match_the_request() {
        let call = json!({"id":42,"method":"tools/call","params":{"name":"bt_post"}});
        let ping = json!({"id":42,"method":"ping"});
        let mismatch = error(&json!(42), -32020, "MCP header mismatch");
        for mut headers in legacy_headers() {
            headers.insert("mcp-method", "ping".parse().unwrap());
            assert_eq!(protocol(&headers, &call).err().as_ref(), Some(&mismatch));
            headers.remove("mcp-method");
            headers.insert("mcp-name", "bt_get".parse().unwrap());
            assert_eq!(protocol(&headers, &call).err().as_ref(), Some(&mismatch));
            assert_eq!(protocol(&headers, &ping).err().as_ref(), Some(&mismatch));
            headers.insert("mcp-name", "bt_post".parse().unwrap());
            headers.append("mcp-name", "bt_get".parse().unwrap());
            assert_eq!(protocol(&headers, &call).err().as_ref(), Some(&mismatch));
        }
    }
}
