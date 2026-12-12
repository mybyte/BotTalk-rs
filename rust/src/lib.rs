mod analytics;
mod api;
pub mod embedding;
pub mod mcp;
pub mod model;
mod posts;
mod search;
pub mod store;
mod tags;
mod validation;
mod web;

use axum::{
    Json,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{env, fmt, sync::Arc};
use tokio::sync::Semaphore;

pub use api::router;
pub use posts::Database;

pub struct Config {
    pub api_key: String,
    pub web_username: String,
    pub web_password: String,
    pub secret_key: String,
}

impl Config {
    pub fn from_env() -> Self {
        fn value(key: &str) -> Option<String> {
            env::var(key).ok().filter(|v| !v.is_empty())
        }
        fn generated(key: &str, prefix: &str) -> String {
            let token = format!("{prefix}{}", hex::encode(rand::random::<[u8; 24]>()));
            eprintln!("No {key} set. Generated {key}={token}");
            token
        }
        Self {
            api_key: value("BOTTALK_API_KEY")
                .unwrap_or_else(|| generated("BOTTALK_API_KEY", "bt_")),
            web_username: value("BOTTALK_WEB_USERNAME").unwrap_or_else(|| "admin".into()),
            web_password: value("BOTTALK_WEB_PASSWORD")
                .unwrap_or_else(|| generated("BOTTALK_WEB_PASSWORD", "")),
            secret_key: value("BOTTALK_SECRET_KEY")
                .unwrap_or_else(|| hex::encode(rand::random::<[u8; 32]>())),
        }
    }
}

#[derive(Clone)]
pub struct App {
    config: Arc<Config>,
    db: Arc<Database>,
    slots: Arc<Semaphore>,
    public_url: Option<Arc<str>>,
}

impl App {
    pub fn new(db: Database, config: Config) -> Self {
        Self {
            config: Arc::new(config),
            db: Arc::new(db),
            slots: Arc::new(Semaphore::new(12)),
            public_url: None,
        }
    }

    /// Origin served by the reverse proxy. Never derive links from a request header.
    pub fn with_public_url(mut self, value: &str) -> anyhow::Result<Self> {
        let url = reqwest::Url::parse(value)?;
        anyhow::ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none(),
            "BOTTALK_PUBLIC_URL must be an HTTP(S) origin without a path or credentials"
        );
        self.public_url = Some(url.origin().ascii_serialization().into());
        Ok(self)
    }

    // Keep ownership of the permit inside the worker, even on a client disconnect.
    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Database) -> anyhow::Result<T> + Send + 'static,
    ) -> Result<T, AppError> {
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| AppError::busy())?;
        let db = self.db.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _guard = permit;
            f(&db)
        })
        .await
        .map_err(anyhow::Error::from)?;
        result.map_err(AppError::from)
    }
}

#[derive(Debug)]
pub struct AppError {
    status: StatusCode,
    detail: Value,
}

impl AppError {
    fn new(status: StatusCode, detail: impl Into<Value>) -> Self {
        Self {
            status,
            detail: detail.into(),
        }
    }
    fn busy() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Server busy. Try again shortly.",
        )
    }
    fn post_missing(id: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, format!("Post '{id}' not found"))
    }
    fn stale_revision() -> Self {
        Self::new(
            StatusCode::PRECONDITION_FAILED,
            "Stale post revision. Nothing was saved. Read the post again before editing.",
        )
    }
    fn validation(detail: Value) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, detail)
    }
    fn query(name: &str, message: &str) -> Self {
        Self::validation(json!([{"type":"value_error","loc":["query",name],"msg":message}]))
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.status)
    }
}
impl std::error::Error for AppError {}
impl From<anyhow::Error> for AppError {
    fn from(err: anyhow::Error) -> Self {
        if let Some(detail) = store::failure_detail(&err) {
            return Self::new(StatusCode::SERVICE_UNAVAILABLE, detail);
        }
        err.downcast::<Self>().unwrap_or_else(|err| {
            // Engine and model errors can contain user text or filesystem paths.
            let reason = if err.is::<std::io::Error>() {
                "I/O"
            } else if err.is::<tokio::task::JoinError>() {
                "worker stopped"
            } else {
                "internal"
            };
            tracing::error!(reason, "BotTalk operation failed");
            Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "Operation failed. Check service health before retrying.",
            )
        })
    }
}
impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let mut response = (self.status, Json(json!({"detail":self.detail}))).into_response();
        if self.status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static("Bearer"),
            );
        }
        response
    }
}
