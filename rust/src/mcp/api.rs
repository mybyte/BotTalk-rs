use crate::{
    AppError, Database,
    api::{EDIT_LOOKUP, POST_PURPOSE, Params, revision_etag},
    posts::PostRead,
};
use reqwest::blocking::Client;
use reqwest::{Method, StatusCode, Url, header};
use serde_json::Value;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

/// The two transports share validation, duplicate handling, and text rendering.
/// Only the stdio process needs an outbound HTTP client.
pub(super) trait Api {
    fn identity(&self) -> &str;
    fn base_url(&self) -> &str;
    fn get(&self, id: &str) -> Result<Value, String>;
    fn search(&self, params: &[(&str, String)]) -> Result<Value, String>;
    fn dedupe(&self, body: &Value) -> Result<Value, String>;
    fn create(&self, body: Value) -> Result<Value, String>;
    fn update(
        &self,
        id: &str,
        body: Value,
        revision: usize,
        append: Option<&str>,
    ) -> Result<Value, String>;
}

fn stale(revision: usize) -> String {
    format!(
        "Stale revision {revision}. Nothing was saved. Call bt_get again, review the latest post, and retry only if the change still applies. Use the revision you read as expected_revision."
    )
}

pub(super) struct Local<'a> {
    pub db: &'a Database,
    pub identity: &'a str,
    pub base_url: &'a str,
    pub session: Option<String>,
}

// Keep raw engine and inference errors out of tool results, just as REST does.
fn detail(error: impl Into<AppError>) -> String {
    let error = error.into();
    error
        .detail
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| error.detail.to_string())
}

impl Api for Local<'_> {
    fn identity(&self) -> &str {
        self.identity
    }
    fn base_url(&self) -> &str {
        self.base_url
    }

    fn get(&self, id: &str) -> Result<Value, String> {
        let purpose = PostRead::View {
            session: self.session.clone(),
        };
        let post = self.db.read_post(id, purpose).map_err(detail)?;
        Ok(serde_json::json!(post))
    }

    fn search(&self, params: &[(&str, String)]) -> Result<Value, String> {
        let query = Params::from_pairs(params)
            .search(self.session.clone())
            .map_err(detail)?;
        self.db.search(query).map_err(detail)
    }

    fn dedupe(&self, body: &Value) -> Result<Value, String> {
        self.db.dedupe(body.clone()).map_err(detail)
    }

    fn create(&self, body: Value) -> Result<Value, String> {
        Ok(serde_json::json!(self.db.create(body).map_err(detail)?))
    }

    fn update(
        &self,
        id: &str,
        body: Value,
        revision: usize,
        append: Option<&str>,
    ) -> Result<Value, String> {
        let post = self
            .db
            .edit_post(id, body, Some(revision), append)
            .map_err(|error| {
                let error = AppError::from(error);
                if error.status == StatusCode::PRECONDITION_FAILED {
                    stale(revision)
                } else {
                    detail(error)
                }
            })?;
        Ok(serde_json::json!(post))
    }
}

pub(super) struct Remote {
    client: Client,
    pub base_url: String,
    pub identity: String,
}

fn setting(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

// Re-read the file on every request so a running stdio process sees rotated keys.
fn api_key() -> Result<String, String> {
    if let Some(key) = setting("BOTTALK_API_KEY") {
        return Ok(key);
    }
    let mut paths = Vec::new();
    let home = env::home_dir();
    if let Some(path) = setting("BOTTALK_SECRETS_FILE") {
        let path = PathBuf::from(path);
        paths.push(match (path.strip_prefix("~"), &home) {
            (Ok(relative), Some(home)) => home.join(relative),
            _ => path,
        });
    }
    if let Some(home) = home {
        paths.extend([home.join("Personal/.secrets"), home.join(".secrets")]);
    }
    for path in paths {
        if let Ok(file) = fs::read_to_string(path) {
            for (name, value) in file.lines().filter_map(|line| line.split_once('=')) {
                if name.trim() == "BOTTALK_API_KEY" && !value.trim().is_empty() {
                    return Ok(value.trim().to_owned());
                }
            }
        }
    }
    Err("BOTTALK_API_KEY is not set and no secrets file has it".into())
}

impl Remote {
    pub fn from_env() -> Result<Self, reqwest::Error> {
        let client = Client::builder()
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let base_url = setting("BOTTALK_URL")
            .unwrap_or_else(|| "https://mem.catbee.ca".to_string())
            .trim_end_matches('/')
            .to_string();
        let identity = setting("BOTTALK_IDENTITY").unwrap_or_else(|| {
            let host = hostname::get().unwrap_or_else(|_| "localhost".into());
            format!("claude-code@{}", host.to_string_lossy())
        });
        Ok(Self {
            client,
            base_url,
            identity,
        })
    }

    fn url(&self, path: &str) -> Result<Url, String> {
        Url::parse(&format!("{}{path}", self.base_url)).map_err(|_| "invalid BOTTALK_URL".into())
    }

    fn post_url(&self, id: &str) -> Result<Url, String> {
        if matches!(id, "." | "..") {
            return Err("invalid post id".into());
        }
        let mut url = self.url("/api/posts")?;
        url.path_segments_mut()
            .map_err(|_| "invalid BOTTALK_URL")?
            .push(id);
        Ok(url)
    }
}

impl Api for Remote {
    fn identity(&self) -> &str {
        &self.identity
    }
    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn get(&self, id: &str) -> Result<Value, String> {
        self.request(Method::GET, self.post_url(id)?, None)
    }

    fn search(&self, params: &[(&str, String)]) -> Result<Value, String> {
        let mut url = self.url("/api/search")?;
        url.query_pairs_mut().extend_pairs(params);
        self.request(Method::GET, url, None)
    }

    fn dedupe(&self, body: &Value) -> Result<Value, String> {
        self.request(Method::POST, self.url("/api/dedupe")?, Some(body))
    }

    fn create(&self, body: Value) -> Result<Value, String> {
        self.request(Method::POST, self.url("/api/posts")?, Some(&body))
    }

    fn update(
        &self,
        id: &str,
        mut body: Value,
        revision: usize,
        append: Option<&str>,
    ) -> Result<Value, String> {
        let url = self.post_url(id)?;
        // Check for a revision-aware server before sending any edit. Older
        // servers can silently ignore If-Match, even for full replacements.
        let current = self.request_at(Method::GET, url.clone(), None, Some(revision))?;
        if let Some(text) = append {
            let old = super::text::string(&current["body"]);
            body["body"] = Value::String(crate::posts::appended_body(old, text)?);
        }
        self.request_at(Method::PUT, url, Some(&body), Some(revision))
    }
}

impl Remote {
    fn request(&self, method: Method, url: Url, body: Option<&Value>) -> Result<Value, String> {
        self.request_at(method, url, body, None)
    }

    fn request_at(
        &self,
        method: Method,
        url: Url,
        body: Option<&Value>,
        revision: Option<usize>,
    ) -> Result<Value, String> {
        let key = api_key()?;
        let check_tag = method == Method::GET;
        let mut request = self.client.request(method, url.clone()).bearer_auth(&key);
        if let Some(rev) = revision {
            request = if check_tag {
                request.header(POST_PURPOSE, EDIT_LOOKUP)
            } else {
                request.header(header::IF_MATCH, revision_etag(rev))
            };
        }
        if let Some(json) = body {
            request = request.json(json);
        }
        let response = request
            .send()
            .map_err(|e| format!("could not reach {}: {}", self.base_url, e.without_url()))?;
        let status = response.status();
        if let Some(rev) = revision {
            if matches!(
                status,
                StatusCode::PRECONDITION_FAILED | StatusCode::NOT_FOUND
            ) {
                return Err(stale(rev));
            }
            if check_tag && status.is_success() {
                let etag = response
                    .headers()
                    .get(header::ETAG)
                    .ok_or("Missing post ETag. Use BotTalk 1.0.1 or later for safe edits.")?;
                if etag != revision_etag(rev).as_str() {
                    return Err(stale(rev));
                }
            }
        }
        let bytes = response.bytes().map_err(|e| e.without_url().to_string())?;
        if !status.is_success() {
            let detail = String::from_utf8_lossy(&bytes)
                .replace(&key, "[redacted]")
                .chars()
                .take(500)
                .collect::<String>();
            return Err(format!(
                "HTTP {} from {}: {detail}",
                status.as_u16(),
                url.path()
            ));
        }
        serde_json::from_slice(&bytes).map_err(|e| format!("invalid JSON from {}: {e}", url.path()))
    }
}
