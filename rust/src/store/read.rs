use super::{DIMENSIONS, Predicate, Snapshot, TERM_FIELDS, history_id, timestamp};
use crate::model::{Entry, Event, Filter, Post};
use anyhow::{Context, Result, bail, ensure};
use bson::{Bson, Document, binary::Vector, deserialize_from_document, doc};
use tinykitten_store::{BsonKey, FindOptions, Projection, Sort, parse_filter};

/// One predicate for find(), filtered BM25 hits and the vector $match stage.
pub(super) fn query(filter: &Filter) -> Document {
    let mut query = Document::new();
    if let Some(identity) = filter.identity.as_deref().filter(|s| !s.is_empty()) {
        query.insert("identity", identity);
    }
    match filter.statuses.as_slice() {
        [] => {}
        [status] => {
            query.insert("status", status);
        }
        statuses => {
            query.insert("status", doc! { "$in": statuses });
        }
    }
    if !filter.tags.is_empty() {
        let op = if filter.all_tags { "$all" } else { "$in" };
        query.insert("tags", doc! { (op): &filter.tags });
    }
    let mut dates = Document::new();
    if let Some(start) = filter.created_after {
        dates.insert("$gte", timestamp(start));
    }
    if let Some(end) = filter.created_before {
        dates.insert("$lt", timestamp(end));
    }
    if !dates.is_empty() {
        query.insert("created_at", dates);
    }
    query
}

fn post_projection() -> Projection {
    Projection::include([
        "title",
        "summary",
        "tags",
        "body",
        "identity",
        "status",
        "superseded_by",
        "created_at",
        "updated_at",
        "modified_at",
        "human_annotation",
        "revision",
    ])
}

fn read_vector(row: &Document, name: &str) -> Result<Vec<i8>> {
    if let Some(Bson::Binary(binary)) = row.get(name)
        && let Vector::Int8(values) = Vector::try_from(binary)?
        && values.len() == DIMENSIONS
    {
        return Ok(values);
    }
    bail!("expected a {DIMENSIONS}-dimensional INT8 {name}")
}

fn read_tags(row: &Document) -> Result<Vec<String>> {
    row.get_array("tags")?
        .iter()
        .map(|t| t.as_str().map(str::to_owned).context("invalid tag"))
        .collect()
}

fn public_id(row: &mut Document) -> Result<()> {
    let id = row.remove("_id").context("missing primary key")?;
    row.insert("id", id);
    Ok(())
}

impl Snapshot<'_> {
    pub(super) fn check_vectors(&self) -> Result<()> {
        let options = FindOptions::new().with_projection(Projection::include([
            "summary_embedding",
            "search_embedding",
        ]));
        for row in self
            .repo
            .posts
            .find_with_options(&self.txn, &Predicate::all(), &options)?
        {
            let row = row?.to_document()?;
            read_vector(&row, "summary_embedding")?;
            read_vector(&row, "search_embedding")?;
        }
        Ok(())
    }

    /// Fetch by primary keys in batches. The order of the caller's page, and
    /// each post's audit sequence, must survive the engine's key ordering.
    fn hydrate(&self, rows: impl IntoIterator<Item = Result<Document>>) -> Result<Vec<Post>> {
        let mut posts: Vec<Post> = Vec::new();
        let mut keys = Vec::new();
        for row in rows {
            let mut row = row?;
            let revision = usize::try_from(row.get_i64("revision")?)?;
            public_id(&mut row)?;
            row.insert("update_history", Bson::Array(Vec::new()));
            let post: Post = deserialize_from_document(row)?;
            let index = posts.len();
            posts.push(post);
            for seq in 1..=revision {
                keys.push((index, seq, history_id(&posts[index].id, seq)));
                if keys.len() == 256 {
                    self.append_history(&mut posts, &keys)?;
                    keys.clear();
                }
            }
        }
        if !keys.is_empty() {
            self.append_history(&mut posts, &keys)?;
        }
        Ok(posts)
    }

    fn append_history(&self, posts: &mut [Post], keys: &[(usize, usize, String)]) -> Result<()> {
        let rows = self
            .repo
            .history
            .engine()
            .get_many(&self.txn, keys.iter().map(|(_, _, id)| id.as_str()))?;
        for (index, seq, id) in keys {
            let row = rows
                .get(&BsonKey::from(id.as_str()))
                .with_context(|| format!("missing history {id}"))?
                .to_document()?;
            let post = &mut posts[*index];
            ensure!(
                row.get_str("post_id")? == post.id && row.get_i64("seq")? == *seq as i64,
                "mismatched history {id}"
            );
            post.update_history.push(deserialize_from_document(row)?);
        }
        Ok(())
    }

    pub(super) fn decode_entry(&self, row: Document) -> Result<Entry> {
        let mut terms = [const { String::new() }; 4];
        for (field, slot) in TERM_FIELDS.iter().zip(&mut terms) {
            *slot = row.get_str(field)?.to_owned();
        }
        Ok(Entry {
            search_text: row.get_str("search_text")?.to_owned(),
            summary_embedding: read_vector(&row, "summary_embedding")?,
            search_embedding: read_vector(&row, "search_embedding")?,
            terms,
            post: self.hydrate([Ok(row)])?.pop().context("missing post")?,
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<Entry>> {
        self.repo
            .posts
            .get(&self.txn, id)?
            .map(|row| self.decode_entry(row.to_document()?))
            .transpose()
    }

    pub fn posts(&self, ids: &[String]) -> Result<Vec<Post>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = self
            .repo
            .posts
            .engine()
            .get_many(&self.txn, ids.iter().map(String::as_str))?;
        let fields = post_projection();
        self.hydrate(
            ids.iter()
                .filter_map(|id| rows.get(&BsonKey::from(id.as_str())))
                .map(|row| Ok(row.project(&fields)?)),
        )
    }

    pub fn count(&self) -> Result<usize> {
        // Every post has exactly one creation key. Count without fetching values.
        let index = self.repo.posts.engine().index_at(&self.txn, "created")?;
        Ok(usize::try_from(index.stats(&self.txn)?.entry_count)?)
    }

    fn ordered(
        &self,
        filter: &Predicate,
        skip: usize,
        limit: usize,
        modified: bool,
    ) -> Result<Vec<Post>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let sort = if modified {
            Sort::desc("modified_at").then_desc("created_at")
        } else {
            Sort::desc("created_at")
        };
        let options = FindOptions::new()
            .with_sort(sort)
            .with_skip(skip)
            .with_limit(limit)
            .with_projection(post_projection());
        let rows = self
            .repo
            .posts
            .find_with_options(&self.txn, filter, &options)?;
        self.hydrate(rows.map(|row| Ok(row?.to_document()?)))
    }

    pub fn page(
        &self,
        filter: &Filter,
        skip: usize,
        limit: usize,
        modified: bool,
    ) -> Result<(Vec<Post>, usize)> {
        let doc = query(filter);
        let predicate = parse_filter(&doc)?;
        let total = if doc.is_empty() {
            self.count()?
        } else {
            let options = FindOptions::new().with_projection(Projection::include(["_id"]));
            self.repo
                .posts
                .find_with_options(&self.txn, &predicate, &options)?
                .try_fold(0usize, |n, row| row.map(|_| n + 1))?
        };
        let posts = if skip >= total {
            Vec::new()
        } else {
            self.ordered(&predicate, skip, limit, modified)?
        };
        Ok((posts, total))
    }

    pub fn related(&self, id: &str, tags: &[String]) -> Result<(Vec<Post>, Vec<Post>)> {
        let reverse = self.ordered(&Predicate::eq("superseded_by", id), 0, 50, false)?;
        let neighbors = if tags.is_empty() {
            Vec::new()
        } else {
            let other = Predicate::and([Predicate::ne("_id", id), Predicate::in_("tags", tags)]);
            self.ordered(&other, 0, usize::MAX, false)?
        };
        Ok((reverse, neighbors))
    }

    fn projected(&self, fields: &[&str]) -> Result<impl Iterator<Item = Result<Document>> + '_> {
        let options =
            FindOptions::new().with_projection(Projection::include(fields.iter().copied()));
        Ok(self
            .repo
            .posts
            .find_with_options(&self.txn, &Predicate::all(), &options)?
            .map(|row| Ok(row?.to_document()?)))
    }

    pub(crate) fn tag_rows(
        &self,
        titles: bool,
    ) -> Result<impl Iterator<Item = Result<(String, Vec<String>)>> + '_> {
        let fields: &[&str] = if titles {
            &["tags", "title"]
        } else {
            &["tags"]
        };
        Ok(self.projected(fields)?.map(move |row| {
            let row = row?;
            let title = if titles {
                row.get_str("title")?.chars().take(70).collect()
            } else {
                String::new()
            };
            Ok((title, read_tags(&row)?))
        }))
    }

    pub fn analytics_posts(&self) -> Result<Vec<Post>> {
        self.projected(&["title", "identity", "tags"])?
            .map(|row| {
                let row = row?;
                Ok(Post {
                    id: row.get_str("_id")?.to_owned(),
                    title: row.get_str("title")?.to_owned(),
                    identity: row.get_str("identity")?.to_owned(),
                    tags: read_tags(&row)?,
                    ..Post::default()
                })
            })
            .collect()
    }

    pub fn events(&self, since: &str) -> Result<Vec<Event>> {
        self.event_rows(since)?.collect()
    }

    pub(super) fn event_rows(
        &self,
        since: &str,
    ) -> Result<impl Iterator<Item = Result<Event>> + '_> {
        let options = FindOptions::new().with_sort(Sort::asc("date").then_asc("timestamp"));
        Ok(self
            .repo
            .events
            .find_with_options(&self.txn, &Predicate::gte("date", since), &options)?
            .map(|row| {
                let mut row = row?.to_document()?;
                public_id(&mut row)?;
                Ok(deserialize_from_document(row)?)
            }))
    }
}
