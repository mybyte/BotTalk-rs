use super::{Repo, TERM_FIELDS, TEXT_INDEX};
use anyhow::{Context, Result, ensure};
use bson::{Document, doc};
use std::{fs, path::Path};
use tinykitten_store::{
    AnalyzerSpec, Collection, Config, Durability, Filter, IndexHint, IndexModel, IndexSpec,
    IndexState,
    SortDirection::{Ascending, Descending},
    Store, TextFieldSpec, TextIndexModel, TextIndexOptions,
};

const SCHEMA: i32 = 1;
const ENGINE: &str = "4c8efcedfbacefd906afa9580548f5c9af9ae401";
const ANALYZER: &str = "bottalk-terms-v1";

fn metadata(fingerprint: &str) -> Document {
    doc! { "_id": "schema", "version": SCHEMA, "engine": ENGINE,
    "analyzer": ANALYZER, "fingerprint": fingerprint }
}

fn text_mapping() -> Result<TextIndexModel> {
    let fields = TERM_FIELDS
        .iter()
        .enumerate()
        .map(|(i, name)| TextFieldSpec {
            field_id: i as u32 + 1,
            path: name.to_string(),
            analyzer: AnalyzerSpec::whitespace(),
            index_options: TextIndexOptions::DocsAndFreqs,
            norms: true,
            position_gap: 100,
            offset_gap: 1,
        })
        .collect();
    Ok(TextIndexModel::new(TEXT_INDEX, fields)?)
}

fn connect(path: &Path) -> Result<Store> {
    let open = || {
        Store::open_with_config(
            path,
            Config {
                durability: Durability::WalSync,
                ..Config::default()
            },
        )
    };
    let result = open();
    #[cfg(windows)]
    if let Err(tinykitten_store::TinyKittenError::Io(error)) = &result
        && error.raw_os_error() == Some(5)
        && path.join("LOCK.new").is_file()
    {
        retire_stale_lock(path).context("could not recover an interrupted TigerKitten open")?;
        return Ok(open()?);
    }
    Ok(result?)
}

// At 4c8efce, Windows can reject MoveFileExW when TigerKitten still holds
// the previous LOCK open after an unclean exit. Only retry if we can win
// the same OS election, lock both generations, and identify our own failed
// replacement. Never break a held lock or touch an unknown file format.
#[cfg(windows)]
fn retire_stale_lock(path: &Path) -> Result<()> {
    use std::io::Read;
    let lock = |name| -> Result<fs::File> {
        let file = path.join(name);
        ensure!(file.symlink_metadata()?.is_file(), "invalid {name}");
        let handle = fs::OpenOptions::new().read(true).write(true).open(file)?;
        handle.try_lock()?;
        Ok(handle)
    };
    let _election = lock("OWNER.lock")?;
    let previous = lock("LOCK")?;
    let candidate = lock("LOCK.new")?;
    let pid = |file: &fs::File| -> Result<u32> {
        let mut contents = String::new();
        file.take(128).read_to_string(&mut contents)?;
        let mut lines = contents.lines();
        let pid = lines.next().context("missing lock PID")?.parse()?;
        lines
            .next()
            .context("missing process start")?
            .parse::<u64>()?;
        ensure!(
            lines.next() == Some("tinykitten-advisory-lock-v1") && lines.next().is_none(),
            "unknown lock format"
        );
        Ok(pid)
    };
    pid(&previous)?;
    ensure!(
        pid(&candidate)? == std::process::id(),
        "unexpected lock owner"
    );
    fs::remove_file(path.join("LOCK"))?;
    Ok(())
}

impl Repo {
    pub fn healthy(&self) -> bool {
        self.store.stats().write_availability.writable && self.text_progress().is_ok()
    }

    fn indexes(&self) -> Result<[(&Collection, Vec<IndexModel>); 3]> {
        Ok([
            (
                &self.posts,
                vec![
                    IndexModel::new("author", IndexSpec::single_field("identity")?)?,
                    IndexModel::new("tags", IndexSpec::single_field("tags")?)?,
                    IndexModel::new("replaced", IndexSpec::single_field("superseded_by")?)?,
                    IndexModel::new("created", IndexSpec::single_field("created_at")?)?,
                    IndexModel::new(
                        "status_created",
                        IndexSpec::compound([("status", Ascending), ("created_at", Descending)])?,
                    )?,
                    IndexModel::new(
                        "modified",
                        IndexSpec::compound([
                            ("modified_at", Descending),
                            ("created_at", Descending),
                        ])?,
                    )?,
                ],
            ),
            (
                &self.history,
                vec![IndexModel::new(
                    "versions",
                    IndexSpec::compound([("post_id", Ascending), ("seq", Ascending)])?.unique()?,
                )?],
            ),
            (
                &self.events,
                vec![IndexModel::new(
                    "timeline",
                    IndexSpec::compound([("date", Ascending), ("timestamp", Ascending)])?,
                )?],
            ),
        ])
    }

    fn check_indexes(&self) -> Result<()> {
        for (collection, models) in self.indexes()? {
            for model in models {
                let index = collection.engine().index(model.name())?;
                ensure!(
                    index.state()? == IndexState::Ready && index.spec()? == *model.spec(),
                    "invalid {} index on {}",
                    model.name(),
                    collection.name()
                );
            }
        }
        let text = self.posts.text_index(TEXT_INDEX)?;
        ensure!(
            text.state()? == IndexState::Ready
                && TextIndexModel::from(&text.spec()?) == text_mapping()?,
            "text mapping is incomplete or incompatible"
        );
        self.await_text()
    }

    pub fn init(path: &Path, fingerprint: &str) -> Result<()> {
        fs::create_dir_all(path)?;
        ensure!(
            fs::read_dir(path)?.next().is_none(),
            "init requires an empty data directory"
        );
        ensure!(
            !fingerprint.is_empty() && !fingerprint.starts_with("rebuilding"),
            "invalid model fingerprint"
        );
        let store = connect(path)?;
        let repo = Repo {
            posts: store.create_collection("posts")?,
            history: store.create_collection("post_history")?,
            events: store.create_collection("events")?,
            meta: store.create_collection("meta")?,
            pending_text: Default::default(),
            store,
        };
        for (collection, models) in repo.indexes()? {
            collection.create_indexes(models)?;
        }
        repo.posts.create_text_indexes([text_mapping()?])?;
        repo.check_indexes()?;
        // This is the completion marker. Interrupted initialization cannot be served.
        repo.store
            .write_txn(|txn| repo.meta.insert(txn, metadata(fingerprint)))?;
        repo.store.checkpoint()?;
        Ok(())
    }

    pub fn open(path: &Path, fingerprint: &str) -> Result<Self> {
        let repo = Self::open_maintenance(path)?;
        let stored = repo.fingerprint()?;
        ensure!(
            !stored.starts_with("rebuilding"),
            "model rebuild incomplete, resume re-embedding"
        );
        ensure!(
            stored == fingerprint,
            "embedding fingerprint mismatch, run re-embedding"
        );
        repo.check_indexes()?;
        repo.snapshot().check_vectors()?;
        Ok(repo)
    }

    pub fn open_maintenance(path: &Path) -> Result<Self> {
        // Store::open can initialize a database. Never do so on a missing volume.
        ensure!(
            path.join("MANIFEST.a").is_file() || path.join("MANIFEST.b").is_file(),
            "missing TigerKitten database at {} (check the volume or run init)",
            path.display()
        );
        let store = connect(path)?;
        let repo = Repo {
            posts: store.collection("posts")?,
            history: store.collection("post_history")?,
            events: store.collection("events")?,
            meta: store.collection("meta")?,
            pending_text: Default::default(),
            store,
        };
        // Maintenance must still be able to repair a failed index build.
        let schema = repo.schema()?;
        ensure!(
            schema.get_i32("version")? == SCHEMA
                && schema.get_str("engine")? == ENGINE
                && schema.get_str("analyzer")? == ANALYZER,
            "incompatible BotTalk schema"
        );
        Ok(repo)
    }

    fn schema(&self) -> Result<Document> {
        Ok(self
            .meta
            .get(&self.store.begin_read(), "schema")?
            .context("incomplete BotTalk initialization")?
            .to_document()?)
    }

    pub fn fingerprint(&self) -> Result<String> {
        Ok(self.schema()?.get_str("fingerprint")?.to_owned())
    }

    pub fn set_fingerprint(&self, fingerprint: &str) -> Result<()> {
        ensure!(!fingerprint.is_empty(), "invalid model fingerprint");
        self.store
            .write_txn(|txn| self.meta.replace(txn, "schema", metadata(fingerprint)))?;
        Ok(())
    }

    pub fn size_bytes(&self) -> u64 {
        fn size(dir: &Path) -> u64 {
            fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|item| match item.metadata() {
                    Ok(meta) if meta.is_file() => meta.len(),
                    Ok(meta) if meta.is_dir() => size(&item.path()),
                    _ => 0,
                })
                .sum()
        }
        size(self.store.engine().path())
    }

    pub fn backup(&self, dest: &Path) -> Result<()> {
        self.store.engine().backup(dest)?;
        Ok(())
    }

    pub fn verify(&self) -> Result<()> {
        self.check_indexes()?;
        self.store.commit_text_indexes()?;
        let report = self.store.engine().verify_live()?;
        ensure!(
            report.is_ok(),
            "database integrity errors: {:?}",
            report.issues()
        );
        let read = self.snapshot();
        let mut revisions = 0u64;
        for row in self
            .posts
            .find(&read.txn, &Filter::all(), &IndexHint::Auto)?
        {
            let entry = read.decode_entry(row?.to_document()?)?;
            revisions += entry.post.update_history.len() as u64;
        }
        ensure!(
            revisions
                == self
                    .history
                    .engine()
                    .index("versions")?
                    .stats(&read.txn)?
                    .entry_count,
            "orphaned post history"
        );
        for event in read.event_rows("")? {
            let event = event?;
            ensure!(
                event.date == event.timestamp.date_naive().to_string(),
                "event date does not match UTC timestamp"
            );
        }
        Ok(())
    }

    /// Run under the offline owner lock. Only drop BotTalk-owned indexes.
    /// A retry can recreate missing or partially built indexes after a crash.
    pub fn reindex(&self) -> Result<()> {
        for (collection, models) in self.indexes()? {
            for index in collection.engine().indexes()? {
                if models.iter().any(|m| m.name() == index.name()) {
                    collection.engine().drop_index(index.name())?;
                }
            }
            collection.create_indexes(models)?;
        }
        if self
            .posts
            .text_indexes()?
            .iter()
            .any(|i| i.name() == TEXT_INDEX)
        {
            self.posts.drop_text_index(TEXT_INDEX)?;
        }
        self.posts.create_text_indexes([text_mapping()?])?;
        self.pending_text
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.verify()
    }
}
