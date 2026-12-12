use crate::{
    AppError, analytics,
    embedding::{DIMS, Embedder},
    model::{Entry, Event, Filter, Post, Related, UpdateRecord},
    store::{Repo, Snapshot},
    tags::Tags,
    validation::{Body, check_body_size, validate},
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Duration, Utc};
use regex::Regex;
use rust_stemmers::{Algorithm, Stemmer};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, LazyLock, Mutex};

pub struct Database {
    pub(crate) repo: Repo,
    pub(crate) model: Arc<dyn Embedder>,
    writes: Mutex<()>,
    now: fn() -> DateTime<Utc>,
    id: fn() -> String,
}

/// Only a user-facing read contributes to access and conversion analytics.
pub(crate) enum PostRead {
    View { session: Option<String> },
    Lookup,
}

#[derive(Deserialize)]
struct Change {
    identity: String,
    title: Option<String>,
    summary: Option<String>,
    tags: Option<Vec<String>>,
    body: Option<String>,
    status: Option<String>,
    superseded_by: Option<String>,
    human_annotation: Option<String>,
}

pub(crate) fn appended_body(current: &str, append: &str) -> Result<String, String> {
    let body = format!("{}\n\n{}", current.trim_end(), append.trim());
    check_body_size(&body)?;
    Ok(body)
}

pub fn terms(text: &str) -> String {
    static TOKENS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[a-zA-Z0-9]+(?:[._-][a-zA-Z0-9]+)*").unwrap());
    static STEM: LazyLock<Stemmer> = LazyLock::new(|| Stemmer::create(Algorithm::English));
    let mut result = Vec::new();
    for token in TOKENS.find_iter(text) {
        let word = token.as_str().to_ascii_lowercase();
        let process = |s: &str| {
            if s.bytes().all(|b| b.is_ascii_alphabetic()) {
                STEM.stem(s).into_owned()
            } else {
                s.to_owned()
            }
        };
        if word.contains(['.', '-', '_']) {
            result.extend(
                word.split(['.', '-', '_'])
                    .filter(|p| p.len() > 1)
                    .map(process),
            );
        }
        if word.len() > 1 {
            result.push(process(&word));
        }
    }
    result.join(" ")
}

impl Entry {
    fn index_text(&mut self) {
        let p = &self.post;
        self.terms = [
            terms(&p.title),
            terms(&p.summary),
            terms(&p.tags.join(" ")),
            terms(&p.body),
        ];
    }

    fn embed(&mut self, model: &dyn Embedder, summary: bool, new_body: Option<&str>) -> Result<()> {
        self.search_text = format!(
            "{}\n\n{}",
            self.post.summary,
            new_body.unwrap_or(&self.post.body)
        )
        .trim()
        .to_owned();
        if summary {
            self.summary_embedding = model.embed(&self.post.summary)?;
        }
        self.search_embedding = model.embed(&self.search_text)?;
        ensure!(
            self.search_embedding.len() == DIMS && self.summary_embedding.len() == DIMS,
            "invalid embedding dimensions"
        );
        Ok(())
    }
}

impl Database {
    pub fn new(repo: Repo, model: Arc<dyn Embedder>) -> Self {
        // Both text engines break score ties by ascending primary key. Use
        // BSON's timestamp and counter so fresh posts keep their insertion
        // order in these ties, including when two writes share a timestamp.
        Self::with_sources(repo, model, Utc::now, || {
            bson::oid::ObjectId::new().to_hex()
        })
    }

    pub fn with_sources(
        repo: Repo,
        model: Arc<dyn Embedder>,
        now: fn() -> DateTime<Utc>,
        id: fn() -> String,
    ) -> Self {
        Self {
            repo,
            model,
            writes: Mutex::new(()),
            now,
            id,
        }
    }

    pub(crate) fn event(
        &self,
        kind: &str,
        post: Option<&Post>,
        session_id: Option<String>,
    ) -> Event {
        let now = (self.now)();
        Event {
            id: (self.id)(),
            event: kind.into(),
            timestamp: now,
            date: now.date_naive().to_string(),
            post_id: post.map(|p| p.id.clone()),
            tags: post.map(|p| p.tags.clone()).unwrap_or_default(),
            created_at: post.map(|p| p.created_at),
            session_id,
            ..Default::default()
        }
    }

    pub fn create(&self, mut raw: Value) -> Result<Post> {
        validate(Body::Create, &raw)?;
        raw.as_object_mut().unwrap().remove("human_annotation");
        let change: Change = serde_json::from_value(raw)?;
        let mut entry = Entry {
            post: Post {
                title: change.title.context("missing title")?,
                summary: change.summary.context("missing summary")?,
                body: change.body.context("missing body")?,
                identity: change.identity,
                status: change.status.unwrap_or_else(|| "active".into()),
                superseded_by: change.superseded_by,
                ..Default::default()
            },
            ..Default::default()
        };
        entry.embed(&*self.model, true, None)?;
        let _guard = self
            .writes
            .lock()
            .map_err(|_| anyhow::anyhow!("writer unavailable"))?;
        if let Some(tags) = change.tags.filter(|v| !v.is_empty()) {
            entry.post.tags = self.tags()?.expand(&tags, false);
        }
        entry.index_text();
        for _ in 0..4 {
            entry.post.id = (self.id)();
            entry.post.created_at = (self.now)();
            entry.post.modified_at = entry.post.created_at;
            let event = self.event("memory_added", Some(&entry.post), None);
            if self.repo.put(&entry, None, Some(&event))? {
                return Ok(entry.post);
            }
        }
        Err(AppError::busy().into())
    }

    pub fn get(&self, id: &str) -> Result<Option<Post>> {
        Ok(self.repo.snapshot().get(id)?.map(|e| e.post))
    }

    pub(crate) fn read_post(&self, id: &str, purpose: PostRead) -> Result<Post> {
        let post = self.get(id)?.ok_or_else(|| AppError::post_missing(id))?;
        if let PostRead::View { session } = purpose {
            self.access(&post, session)?;
        }
        Ok(post)
    }

    pub fn access(&self, post: &Post, session: Option<String>) -> Result<()> {
        self.repo
            .record(&self.event("memory_access", Some(post), session))
    }

    pub fn related(&self, id: &str) -> Result<Option<Related>> {
        let read = self.repo.snapshot();
        let Some(Entry { post, .. }) = read.get(id)? else {
            return Ok(None);
        };
        let superseded_by = match post.superseded_by.as_deref() {
            Some(target) if !target.is_empty() => read.get(target)?.map(|e| e.post),
            _ => None,
        };
        let (supersedes, related_by_tag) = read.related(id, &post.tags)?;
        Ok(Some(Related {
            post,
            superseded_by,
            supersedes,
            related_by_tag_total: related_by_tag.len(),
            related_by_tag,
        }))
    }

    /// Keep the browser's post and links on one snapshot. The REST related
    /// endpoint is a lookup and does not itself count as a post view.
    pub(crate) fn view_related(&self, id: &str) -> Result<Option<Related>> {
        let links = self.related(id)?;
        if let Some(related) = &links {
            self.access(&related.post, None)?;
        }
        Ok(links)
    }

    pub(crate) fn human_edit(&self, id: &str, mut patch: Value) -> Result<Option<Post>> {
        patch["identity"] = json!("human");
        self.update(id, patch)
    }

    pub fn update(&self, id: &str, raw: Value) -> Result<Option<Post>> {
        self.apply_edit(id, raw, None, None)
    }

    pub(crate) fn edit_post(
        &self,
        id: &str,
        raw: Value,
        expected_revision: Option<usize>,
        append: Option<&str>,
    ) -> Result<Post> {
        self.apply_edit(id, raw, expected_revision, append)?
            .ok_or_else(|| AppError::post_missing(id).into())
    }

    fn apply_edit(
        &self,
        id: &str,
        raw: Value,
        expected_revision: Option<usize>,
        append: Option<&str>,
    ) -> Result<Option<Post>> {
        validate(Body::Update, &raw)?;
        let mut change: Change = serde_json::from_value(raw.clone())?;
        for _ in 0..4 {
            let Some(mut entry) = self.repo.snapshot().get(id)? else {
                if expected_revision.is_some() {
                    return Err(AppError::stale_revision().into());
                }
                return Ok(None);
            };
            let old = &entry.post;
            let expected = old.revision();
            if expected_revision.is_some_and(|rev| rev != expected) {
                return Err(AppError::stale_revision().into());
            }
            if let Some(text) = append {
                change.body = Some(
                    appended_body(&old.body, text)
                        .map_err(|message| AppError::validation(Value::String(message)))?,
                );
            }
            let summary_changed = change.summary.as_ref().is_some_and(|s| s != &old.summary);
            let body_changed = change.body.as_ref().is_some_and(|s| s != &old.body);
            // Compute outside the write transaction. Repo::put checks the
            // revision again inside the transaction after inference.
            let mut prior = json!({});
            macro_rules! apply {
                ($field:ident, $new:expr) => {
                    if let Some(value) = $new
                        && entry.post.$field != value
                    {
                        prior[stringify!($field)] = json!(&entry.post.$field);
                        entry.post.$field = value;
                    }
                };
            }
            apply!(title, change.title.clone());
            apply!(summary, change.summary.clone());
            if summary_changed || body_changed {
                entry.embed(&*self.model, summary_changed, change.body.as_deref())?;
            }
            let _guard = self
                .writes
                .lock()
                .map_err(|_| anyhow::anyhow!("writer unavailable"))?;
            if let Some(tags) = &change.tags {
                apply!(tags, Some(self.tags()?.expand(tags, false)));
            }
            apply!(status, change.status.clone());
            apply!(
                superseded_by,
                raw.get("superseded_by")
                    .map(|_| change.superseded_by.clone())
            );
            apply!(body, change.body.clone());
            apply!(
                human_annotation,
                raw.get("human_annotation")
                    .map(|_| change.human_annotation.clone())
            );
            let fields = prior.as_object().unwrap();
            if fields.is_empty() {
                // A no-op skips put, so check the precondition under the writer lock.
                if expected_revision.is_some()
                    && self.get(id)?.is_none_or(|p| p.revision() != expected)
                {
                    return Err(AppError::stale_revision().into());
                }
                return Ok(Some(entry.post));
            }
            let changes = fields.keys().cloned().collect::<Vec<_>>().join(", ");
            let now = (self.now)();
            entry.post.update_history.push(UpdateRecord {
                identity: change.identity.clone(),
                timestamp: now,
                changes,
                prior,
            });
            entry.post.modified_at = now;
            entry.post.updated_at = Some(now);
            entry.index_text();
            if self.repo.put(&entry, Some(expected), None)? {
                return Ok(Some(entry.post));
            }
            // A conditional edit is only valid for the version its author saw.
            if expected_revision.is_some() {
                return Err(AppError::stale_revision().into());
            }
            tracing::warn!("Edit conflict, re-reading the current revision");
        }
        Err(AppError::busy().into())
    }

    pub fn delete(&self, id: &str) -> Result<bool> {
        let _guard = self
            .writes
            .lock()
            .map_err(|_| anyhow::anyhow!("writer unavailable"))?;
        self.repo.delete(id)
    }

    pub fn tags(&self) -> Result<Tags> {
        Tags::from_rows(self.repo.snapshot().tag_rows(false)?)
    }

    pub(crate) fn lint(&self) -> Result<Value> {
        let tags = Tags::from_rows(self.repo.snapshot().tag_rows(true)?)?;
        Ok(tags.lint())
    }

    pub(crate) fn expand(read: &Snapshot<'_>, filter: &Filter) -> Result<Filter> {
        let mut result = filter.clone();
        if !result.tags.is_empty() {
            result.tags =
                Tags::from_rows(read.tag_rows(false)?)?.expand(&filter.tags, !filter.all_tags);
            if result.tags.is_empty() {
                result.tags.push(String::new());
            }
        }
        Ok(result)
    }

    pub fn page(
        &self,
        filter: &Filter,
        skip: usize,
        limit: usize,
        modified: bool,
    ) -> Result<(Vec<Post>, usize)> {
        let read = self.repo.snapshot();
        read.page(&Self::expand(&read, filter)?, skip, limit, modified)
    }

    pub fn stats(&self) -> Result<(usize, u64)> {
        Ok((self.repo.snapshot().count()?, self.repo.size_bytes()))
    }

    /// Only run offline. Positions in creation order are stable while the
    /// store is exclusively owned. A partial batch is safe to repeat.
    pub fn reembed(&self) -> Result<()> {
        let fingerprint = crate::embedding::fingerprint();
        let marker = format!("rebuilding:{fingerprint}:");
        let current = self.repo.fingerprint()?;
        let mut offset = match current.strip_prefix(&marker) {
            Some(n) => n.parse::<usize>()?,
            None => {
                self.repo.set_fingerprint(&format!("{marker}0"))?;
                0
            }
        };
        loop {
            let (posts, total) =
                self.repo
                    .snapshot()
                    .page(&Filter::default(), offset, 64, false)?;
            ensure!(offset <= total, "invalid re-embedding checkpoint");
            if offset == total {
                break;
            }
            ensure!(!posts.is_empty(), "incomplete rebuild page");
            for post in posts {
                let mut entry = Entry {
                    post,
                    ..Default::default()
                };
                entry.embed(&*self.model, true, None)?;
                self.repo.replace_vectors(&entry)?;
                offset += 1;
            }
            self.repo.set_fingerprint(&format!("{marker}{offset}"))?;
            eprintln!("Re-embedded {offset}/{total}");
        }
        self.repo.verify()?;
        self.repo.set_fingerprint(&fingerprint)
    }

    pub fn report(&self, days: u32) -> Result<Value> {
        let now = (self.now)();
        let first = now.date_naive() - Duration::days(i64::from(days.clamp(1, 3650) - 1));
        let snapshot = self.repo.snapshot();
        let events = snapshot.events(&first.to_string())?;
        let posts = snapshot.analytics_posts()?;
        drop(snapshot);
        Ok(analytics::report(days, now, &events, &posts))
    }
}
