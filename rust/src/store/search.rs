use super::{Repo, Snapshot, TERM_FIELDS, TEXT_INDEX, read, vector};
use crate::model::Filter;
use anyhow::{Context, Result};
use bson::doc;
use std::time::{Duration, Instant};
use tinykitten_aggregate::{AggregateOptions, Pipeline};
use tinykitten_store::{
    Projection, TextIndexFence, TinyKittenError,
    engine::{TextIndexProgress, TextTicketState},
    parse_filter,
    text::{DefaultOperator, MultiFieldQuery, TextConsistency, TextSearchOptions},
};

const TEXT_TIMEOUT: Duration = Duration::from_secs(5);

impl Repo {
    // Keep the oldest outstanding admission. A new commit must not reset a
    // stalled worker's timer, or turn a committed change into a retryable error.
    pub(super) fn track_text(&self, fence: TextIndexFence) {
        if !fence.is_empty() {
            self.pending_text
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_or_insert((Instant::now(), fence));
        }
    }

    pub(super) fn text_progress(&self) -> Result<TextIndexProgress> {
        let index = self.posts.text_index(TEXT_INDEX)?;
        let progress = index.progress()?;
        let id = progress.index_id.0;
        if let Some(message) = progress.failure {
            return Err(TinyKittenError::TextIndexStalled {
                index_id: id,
                message,
            }
            .into());
        }
        if let Some(message) = progress
            .flush_failure
            .as_ref()
            .or(progress.merge_failure.as_ref())
        {
            return Err(TinyKittenError::TextIndexFlushFailed {
                index_id: id,
                message: message.clone(),
            }
            .into());
        }
        let mut pending = self.pending_text.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((started, fence)) = pending.as_ref() {
            if self.store.engine().poll_text_fence(fence)? != TextTicketState::Pending {
                pending.take();
            } else if started.elapsed() >= TEXT_TIMEOUT {
                return Err(stalled(id));
            }
        }
        // A second admission may have arrived while the oldest was pending.
        // Adopt that cut too, including work recovered at startup.
        if pending.is_none() && progress.accepted_sequence > progress.searchable_sequence {
            let target = index.ticket(progress.accepted_sequence)?;
            *pending = Some((Instant::now(), TextIndexFence::new([target])?));
        }
        Ok(progress)
    }

    // The engine's coherent reader waits without a deadline. First catch up to
    // a fixed cut at least as recent as our transaction. Later commits cannot
    // move this target or change the reader pinned by the original snapshot.
    pub(super) fn await_text(&self) -> Result<()> {
        let progress = self.text_progress()?;
        if progress.searchable_sequence >= progress.accepted_sequence {
            return Ok(());
        }
        let index = self.posts.text_index(TEXT_INDEX)?;
        let target = index.ticket(progress.accepted_sequence)?;
        let started = Instant::now();
        while index.poll_ticket(&target)? == TextTicketState::Pending {
            if started.elapsed() >= TEXT_TIMEOUT {
                return Err(stalled(progress.index_id.0));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }
}

fn stalled(index_id: u64) -> anyhow::Error {
    TinyKittenError::TextIndexStalled {
        index_id,
        message: "text index catch-up timed out".into(),
    }
    .into()
}

impl Snapshot<'_> {
    pub fn semantic(&self, filter: &Filter, query: &[i8], k: usize) -> Result<Vec<(String, f64)>> {
        if k == 0 {
            return Ok(Vec::new());
        }
        // The default cosine is raw. The normalized form moves BotTalk's
        // confidence and duplicate thresholds and must not be used here.
        let pipeline = Pipeline::from_bson(&[
            doc! { "$match": read::query(filter) },
            doc! { "$project": { "_id": 1, "search_embedding": 1 } },
            doc! { "$topK": {
                "k": i64::try_from(k)?,
                "by": { "$similarityCosine": ["$$queryVector", "$search_embedding"] },
                "order": -1, "as": "cosine",
            } },
        ])?;
        let options = AggregateOptions::default()
            .with_command_variables(doc! { "queryVector": vector(query)? })?;
        pipeline
            .execute(&self.repo.posts, &self.txn, &options)?
            .map(|row| {
                let doc = row?.into_document()?;
                Ok((doc.get_str("_id")?.to_owned(), doc.get_f64("cosine")?))
            })
            .collect()
    }

    pub fn lexical(
        &self,
        filter: &Filter,
        field: &str,
        terms: &str,
        k: usize,
    ) -> Result<Vec<(String, f64)>> {
        self.repo.await_text()?;
        if terms.trim().is_empty() || k == 0 {
            return Ok(Vec::new());
        }
        let index = ["title", "summary", "tags", "body"]
            .iter()
            .position(|name| *name == field)
            .context("unknown text field")?;
        let query = MultiFieldQuery::new(terms, [(TERM_FIELDS[index], 1.0)], DefaultOperator::Or)?;
        let doc = read::query(filter);
        let predicate = parse_filter(&doc)?;
        let mut options = TextSearchOptions::new()
            .with_consistency(TextConsistency::Coherent)
            .with_projection(Projection::include(doc.keys().cloned()));
        // No general BSON predicate is available on text search. Only an
        // unfiltered query can safely push the limit down into the collector.
        if doc.is_empty() {
            options = options.with_limit(k);
        }
        let cursor = self
            .repo
            .posts
            .search(&self.txn, &query.into(), TEXT_INDEX, &options)?;
        let mut hits = Vec::new();
        for hit in cursor {
            let hit = hit?;
            let row = hit.document.to_document()?;
            if predicate.matches(&row) {
                hits.push((row.get_str("_id")?.to_owned(), f64::from(hit.score)));
                if hits.len() == k {
                    break;
                }
            }
        }
        Ok(hits)
    }
}
