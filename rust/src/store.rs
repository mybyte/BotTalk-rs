//! The only module that knows TigerKitten's catalog, BSON layout and transaction model.
//! Keep a single snapshot alive for all legs of a search, including history hydration.
mod catalog;
mod read;
mod search;
#[cfg(test)]
mod tests;

use crate::{
    embedding::DIMS as DIMENSIONS,
    model::{Entry, Event, Post},
};
use anyhow::{Context, Result, ensure};
use bson::{Bson, Document, binary::Vector, doc};
use chrono::{DateTime, SecondsFormat, Utc};
use std::{sync::Mutex, time::Instant};
use tinykitten_store::{
    Collection, Filter as Predicate, ReadTxn, Store, TextIndexFence, TinyKittenError,
};

const TERM_FIELDS: [&str; 4] = ["terms_title", "terms_summary", "terms_tags", "terms_body"];
const TEXT_INDEX: &str = "post_text";

/// Keep full diagnostics server-side. In particular an uncertain write must
/// never get the generic "try again" advice given for transient API failures.
pub(crate) fn failure_detail(error: &anyhow::Error) -> Option<&'static str> {
    match error.downcast_ref::<TinyKittenError>()? {
        TinyKittenError::DurabilityIndeterminate { .. } => Some(
            "Write outcome unknown. Do not retry until recovery confirms whether the change was saved.",
        ),
        TinyKittenError::WritesDisabled { diagnostic_id, .. } => {
            tracing::error!(diagnostic_id, "Storage has disabled writes until recovery");
            Some("Writes are disabled pending storage recovery.")
        }
        TinyKittenError::TextIndexStalled { index_id, .. }
        | TinyKittenError::TextIndexDropped(index_id)
        | TinyKittenError::TextIndexFlushFailed { index_id, .. } => {
            tracing::error!(index_id, "Post text index unavailable");
            Some("Text search is unavailable. Check index health.")
        }
        _ => None,
    }
}

// A create can lose its acknowledgement before the caller learns the new ID.
// Retain the identifiers needed for reconciliation without logging user text.
fn reconcile(error: &TinyKittenError, operation: &str, id: &str, revision: Option<usize>) {
    if let TinyKittenError::DurabilityIndeterminate {
        txn_id,
        commit_sequence,
        diagnostic_id,
    } = error
    {
        tracing::error!(
            txn_id,
            commit_sequence,
            diagnostic_id,
            operation,
            id,
            revision,
            "Unknown write outcome. Reopen and reconcile before retrying"
        );
    }
}

pub struct Repo {
    store: Store,
    posts: Collection,
    history: Collection,
    events: Collection,
    meta: Collection,
    pending_text: Mutex<Option<(Instant, TextIndexFence)>>,
}

pub struct Snapshot<'a> {
    repo: &'a Repo,
    txn: ReadTxn,
}

// Fixed fractional width keeps the index order chronological, including whole
// seconds, without rounding caller-supplied time bounds to BSON milliseconds.
fn timestamp(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn vector(values: &[i8]) -> Result<Bson> {
    ensure!(
        values.len() == DIMENSIONS,
        "expected a {DIMENSIONS}-dimensional vector"
    );
    Ok(Vector::Int8(values.to_vec()).into())
}

fn post_document(entry: &Entry) -> Result<Document> {
    let p = &entry.post;
    // History is unbounded. Never serialize it as part of the current post.
    let mut row = doc! {
        "_id": &p.id, "identity": &p.identity, "title": &p.title,
        "summary": &p.summary, "body": &p.body, "tags": &p.tags,
        "status": &p.status, "superseded_by": p.superseded_by.as_deref(),
        "human_annotation": p.human_annotation.as_deref(),
        "created_at": timestamp(p.created_at), "updated_at": p.updated_at.map(timestamp),
        "modified_at": timestamp(p.modified_at), "revision": i64::try_from(p.update_history.len())?,
        "search_text": &entry.search_text,
        "summary_embedding": vector(&entry.summary_embedding)?,
        "search_embedding": vector(&entry.search_embedding)?,
    };
    for (field, terms) in TERM_FIELDS.iter().zip(&entry.terms) {
        row.insert(*field, terms);
    }
    Ok(row)
}

fn event_document(event: &Event) -> Result<Document> {
    let mut row = bson::serialize_to_document(event)?;
    row.remove("id");
    row.insert("_id", &event.id);
    row.insert("timestamp", timestamp(event.timestamp));
    Ok(row)
}

fn history_id(id: &str, seq: usize) -> String {
    format!("{id}:{seq}")
}

fn history_document(post: &Post) -> Result<Document> {
    let seq = post.update_history.len();
    let record = post.update_history.last().context("missing edit record")?;
    let mut row = bson::serialize_to_document(record)?;
    row.insert("_id", history_id(&post.id, seq));
    row.insert("post_id", &post.id);
    row.insert("seq", i64::try_from(seq)?);
    Ok(row)
}

impl Repo {
    pub fn snapshot(&self) -> Snapshot<'_> {
        Snapshot {
            repo: self,
            txn: self.store.begin_read(),
        }
    }

    /// False means another writer changed the post. The caller must compute
    /// the change, prior values and any new embeddings from a fresh read.
    pub fn put(
        &self,
        entry: &Entry,
        expected_revision: Option<usize>,
        added: Option<&Event>,
    ) -> Result<bool> {
        let post = &entry.post;
        let id = post.id.as_str();
        let next = expected_revision.map_or(0, |revision| revision.saturating_add(1));
        ensure!(
            post.update_history.len() == next,
            "invalid history length for post {id}"
        );
        ensure!(
            expected_revision.is_none() || added.is_none(),
            "creation event on edit"
        );
        let event = added.map(event_document).transpose()?;
        let row = post_document(entry)?;
        let history = expected_revision
            .map(|_| history_document(post))
            .transpose()?;
        self.text_progress()?;
        let result = (|| -> tinykitten_store::Result<bool> {
            let mut txn = self.store.begin_write();
            let current = self.posts.get_in_write(&txn, id)?;
            match (expected_revision, current) {
                (None, None) => self.posts.insert(&mut txn, row)?,
                (Some(rev), Some(current))
                    if current.field_value("revision")? == Some(Bson::Int64(rev as i64)) =>
                {
                    self.posts.replace(&mut txn, id, row)?;
                }
                _ => return Ok(false),
            }
            if let Some(record) = history {
                self.history.insert(&mut txn, record)?;
            }
            if let Some(event) = event {
                self.events.insert(&mut txn, event)?;
            }
            let commit = self.store.engine().commit_write_with_text_fence(txn)?;
            self.track_text(commit.text_fence);
            Ok(true)
        })()
        .inspect_err(|error| reconcile(error, "put", id, Some(next)));
        match result {
            Err(TinyKittenError::WriteConflict | TinyKittenError::SerializationFailure) => {
                Ok(false)
            }
            other => Ok(other?),
        }
    }

    pub fn delete(&self, id: &str) -> Result<bool> {
        self.text_progress()?;
        // The engine retries only definite serialization/write conflicts.
        let (deleted, commit) = self
            .store
            .write_txn_retry_with_text_fence(|txn| {
                if self.posts.get_in_write(txn, id)?.is_none() {
                    return Ok(false);
                }
                self.history
                    .delete_matching(txn, &Predicate::eq("post_id", id), None)?;
                self.posts.delete(txn, id)?;
                Ok(true)
            })
            .inspect_err(|error| reconcile(error, "delete", id, None))?;
        self.track_text(commit.text_fence);
        Ok(deleted)
    }

    pub fn record(&self, event: &Event) -> Result<()> {
        let row = event_document(event)?;
        Ok(self
            .store
            .write_txn(|txn| self.events.insert(txn, row))
            .inspect_err(|error| reconcile(error, "event", &event.id, None))?)
    }

    /// Offline rebuilds replace derived fields only. An interrupted rebuild
    /// retains the marker in meta, preventing the server from mixing models.
    pub fn replace_vectors(&self, entry: &Entry) -> Result<()> {
        let id = entry.post.id.as_str();
        let mut txn = self.store.begin_write();
        let mut row = self
            .posts
            .get_in_write(&txn, id)?
            .context("missing post during re-embedding")?
            .to_document()?;
        ensure!(
            row.get_i64("revision")? == i64::try_from(entry.post.update_history.len())?,
            "post changed during re-embedding"
        );
        row.insert("summary_embedding", vector(&entry.summary_embedding)?);
        row.insert("search_embedding", vector(&entry.search_embedding)?);
        self.posts.replace(&mut txn, id, row)?;
        self.store.commit_write(txn)?;
        Ok(())
    }
}
