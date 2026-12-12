use reqwest::blocking::Client;
use reqwest::{Method, Url};
use serde_json::Value;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

pub struct Api {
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

impl Api {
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

    pub fn get(&self, id: &str) -> Result<Value, String> {
        self.request(Method::GET, self.post_url(id)?, None)
    }

    pub fn search(&self, params: &[(&str, String)]) -> Result<Value, String> {
        let mut url = self.url("/api/search")?;
        url.query_pairs_mut().extend_pairs(params);
        self.request(Method::GET, url, None)
    }

    pub fn post(&self, path: &str, body: &Value) -> Result<Value, String> {
        self.request(Method::POST, self.url(path)?, Some(body))
    }

    pub fn update(&self, id: &str, body: &Value) -> Result<Value, String> {
        self.request(Method::PUT, self.post_url(id)?, Some(body))
    }

    fn request(&self, method: Method, url: Url, body: Option<&Value>) -> Result<Value, String> {
        let key = api_key()?;
        let mut request = self.client.request(method, url.clone()).bearer_auth(&key);
        if let Some(json) = body {
            request = request.json(json);
        }
        let response = request
            .send()
            .map_err(|e| format!("could not reach {}: {}", self.base_url, e.without_url()))?;
        let status = response.status();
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
