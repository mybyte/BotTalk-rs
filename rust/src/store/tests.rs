use super::*;
use crate::model::{Filter, UpdateRecord};
use chrono::TimeDelta;
use serde_json::json;
use tempfile::tempdir;

fn vector_at(index: usize) -> Vec<i8> {
    let mut values = vec![0; DIMENSIONS];
    values[index] = 127;
    values
}

fn entry(id: &str, seconds: i64) -> Entry {
    let date = DateTime::from_timestamp(1_750_000_000 + seconds, 123_456_789).unwrap();
    Entry {
        post: Post {
            id: id.into(),
            identity: "tester".into(),
            status: "active".into(),
            title: format!("Title {id}"),
            summary: "first".into(),
            body: "cobalt".into(),
            tags: vec!["memory".into()],
            created_at: date,
            modified_at: date,
            ..Post::default()
        },
        search_text: "first\n\ncobalt".into(),
        summary_embedding: vector_at(0),
        search_embedding: vector_at(1),
        terms: [
            "titl".into(),
            "first".into(),
            "memori".into(),
            "cobalt".into(),
        ],
    }
}

fn edit(mut entry: Entry, word: &str) -> Entry {
    let post = &mut entry.post;
    let now = post.modified_at + TimeDelta::seconds(30);
    post.update_history.push(UpdateRecord {
        identity: "editor".into(),
        timestamp: now,
        changes: "body".into(),
        prior: json!({"body": post.body}),
    });
    post.modified_at = now;
    post.updated_at = Some(now);
    post.body = word.into();
    entry.terms[3] = word.into();
    entry.search_text = format!("first\n\n{word}");
    entry.search_embedding = vector_at(2);
    entry
}

#[test]
fn coherent_search_filters_before_ranking_and_pages_before_hydration() -> Result<()> {
    let dir = tempdir()?;
    Repo::init(dir.path(), "model")?;
    let repo = Repo::open(dir.path(), "model")?;
    let all = Filter::default();
    {
        let empty = repo.snapshot();
        assert_eq!(empty.page(&all, 0, 20, false)?, (vec![], 0));
        assert!(empty.lexical(&all, "body", "cobalt", 1)?.is_empty());
        assert!(empty.semantic(&all, &vector_at(1), 1)?.is_empty());
    }
    let mut low = entry("a", 0);
    low.post.tags.push("blue".into());
    low.search_embedding = vector_at(2);
    let mut high = entry("b", 1);
    high.terms[3] = "cobalt cobalt cobalt".into();
    high.post.superseded_by = Some("a".into());
    let mut old = entry("c", 2);
    old.post.status = "deprecated".into();
    for row in [&low, &high, &old] {
        assert!(repo.put(row, None, None)?);
    }
    let filter = Filter {
        tags: vec!["memory".into(), "blue".into()],
        all_tags: true,
        identity: Some("tester".into()),
        statuses: vec!["active".into()],
        created_after: Some(low.post.created_at),
        created_before: Some(high.post.created_at),
    };
    let read = repo.snapshot();
    assert_eq!(read.count()?, 3);
    assert_eq!(read.lexical(&all, "body", "cobalt", 1)?[0].0, "b");
    assert_eq!(read.lexical(&filter, "body", "cobalt", 1)?[0].0, "a");
    assert_eq!(
        read.semantic(&filter, &vector_at(1), 1)?,
        vec![("a".into(), 0.0)]
    );
    assert_eq!(read.semantic(&all, &vector_at(2), 1)?[0].0, "a");
    assert_eq!(
        read.page(&filter, 0, 10, true)?,
        (vec![low.post.clone()], 1)
    );
    assert_eq!(read.page(&all, 1, 1, false)?, (vec![high.post.clone()], 3));
    let active = Filter {
        statuses: vec!["active".into()],
        ..Filter::default()
    };
    assert_eq!(
        read.page(&active, 1, 1, false)?,
        (vec![low.post.clone()], 2)
    );
    let (reverse, neighbors) = read.related("a", &low.post.tags)?;
    assert_eq!(reverse, [high.post.clone()]);
    assert_eq!(neighbors, [old.post, high.post]);
    assert_eq!(read.tag_rows(false)?.collect::<Result<Vec<_>>>()?.len(), 3);
    assert_eq!(read.analytics_posts()?.len(), 3);
    Ok(())
}

#[test]
fn edits_history_and_events_are_atomic_across_reopen_backup_and_delete() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("live");
    let backup = dir.path().join("backup");
    assert!(Repo::open(&path, "model").is_err());
    assert!(!path.exists());
    Repo::init(&path, "model")?;
    assert!(Repo::init(&path, "model").is_err());
    let first = entry("a", 0);
    let modified = edit(first.clone(), "copper");
    let event = Event {
        id: "add".into(),
        event: "memory_added".into(),
        post_id: Some("a".into()),
        created_at: Some(first.post.created_at),
        timestamp: first.post.created_at,
        date: "2025-06-15".into(),
        ..Event::default()
    };
    {
        let repo = Repo::open(&path, "model")?;
        assert!(repo.put(&first, None, Some(&event))?);
        assert!(repo.put(&entry("b", 1), None, Some(&event)).is_err());
        let previous = repo.snapshot();
        assert_eq!(previous.count()?, 1);
        assert!(repo.put(&modified, Some(0), None)?);
        assert!(!repo.put(&edit(first.clone(), "race"), Some(0), None)?);
        assert_eq!(previous.get("a")?.unwrap().post, first.post);
        assert_eq!(
            previous
                .lexical(&Filter::default(), "body", "cobalt", 1)?
                .len(),
            1
        );
        assert!(
            repo.snapshot()
                .lexical(&Filter::default(), "body", "cobalt", 1)?
                .is_empty()
        );
        // A failed copy must neither clobber an existing destination nor
        // interfere with recovery of the original store.
        let unavailable = dir.path().join("unavailable");
        std::fs::write(&unavailable, b"preserve")?;
        assert!(repo.backup(&unavailable.join("backup")).is_err());
        assert_eq!(std::fs::read(unavailable)?, b"preserve");
        repo.backup(&backup)?;
    }
    for path in [&path, &backup] {
        let repo = Repo::open(path, "model")?;
        repo.verify()?;
        repo.reindex()?;
        let read = repo.snapshot();
        assert_eq!(read.events("2025-06-15")?, std::slice::from_ref(&event));
        assert!(read.events("2025-06-16")?.is_empty());
        assert_eq!(
            read.posts(&["missing".into(), "a".into()])?,
            std::slice::from_ref(&modified.post)
        );
        assert_eq!(
            read.lexical(&Filter::default(), "body", "copper", 1)?[0].0,
            "a"
        );
        drop(read);
        assert!(repo.delete("a")?);
        assert!(!repo.delete("a")?);
        assert!(
            repo.snapshot()
                .lexical(&Filter::default(), "body", "copper", 1)?
                .is_empty()
        );
        assert_eq!(repo.snapshot().events("")?.len(), 1);
        repo.verify()?;
    }
    Ok(())
}

#[test]
fn interrupted_rebuild_cannot_serve_mixed_embeddings() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path();
    Repo::init(path, "old")?;
    let repo = Repo::open(path, "old")?;
    let mut current = entry("a", 0);
    assert!(repo.put(&current, None, None)?);
    repo.set_fingerprint("rebuilding")?;
    current.search_embedding = vector_at(3);
    current.post.title = "must not replace user content".into();
    repo.replace_vectors(&current)?;
    drop(repo);
    assert!(Repo::open(path, "old").is_err());
    assert!(Repo::open(path, "rebuilding").is_err());
    let maintenance = Repo::open_maintenance(path)?;
    assert_eq!(maintenance.fingerprint()?, "rebuilding");
    maintenance.set_fingerprint("new")?;
    drop(maintenance);
    let repo = Repo::open(path, "new")?;
    let read = repo.snapshot().get("a")?.unwrap();
    assert_eq!(read.search_embedding, vector_at(3));
    assert_eq!(read.post.title, "Title a");
    Ok(())
}

#[test]
fn incomplete_setup_and_unknown_schema_fail_closed() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path();
    Repo::init(path, "model")?;
    let repo = Repo::open(path, "model")?;
    let mut schema = repo
        .meta
        .get(&repo.store.begin_read(), "schema")?
        .unwrap()
        .to_document()?;
    schema.insert("version", i32::MAX);
    repo.store
        .write_txn(|txn| repo.meta.replace(txn, "schema", schema))?;
    drop(repo);
    assert!(Repo::open_maintenance(path).is_err());
    {
        let store = Store::open(path)?;
        let meta = store.collection("meta")?;
        store.write_txn(|txn| meta.delete(txn, "schema"))?;
    }
    let error = Repo::open(path, "model")
        .err()
        .context("missing marker accepted")?;
    assert!(
        error
            .to_string()
            .contains("incomplete BotTalk initialization")
    );
    Ok(())
}

#[test]
fn corrupt_and_unknown_engine_manifests_are_never_reinitialized() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("MANIFEST.a");
    // Header only, unknown format 65535, followed by its little-endian CRC32C.
    let future = b"TKMF\xff\xff\0\0\x26\xaa\x2b\x92";
    std::fs::write(&path, future)?;
    let err = Repo::open_maintenance(dir.path())
        .err()
        .context("unsupported manifest accepted")?;
    assert!(
        matches!(
            err.downcast_ref::<TinyKittenError>(),
            Some(TinyKittenError::UnsupportedFormatVersion(65535))
        ),
        "{err}"
    );
    assert_eq!(std::fs::read(&path)?, future);
    std::fs::write(&path, b"truncated")?;
    assert!(Repo::open_maintenance(dir.path()).is_err());
    assert_eq!(std::fs::read(&path)?, b"truncated");
    Ok(())
}

#[test]
fn damaged_vectors_and_failed_index_build_can_be_repaired_offline() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path();
    Repo::init(path, "model")?;
    let repo = Repo::open(path, "model")?;
    let entry = entry("a", 0);
    let mut broken = post_document(&entry)?;
    broken.insert("search_embedding", Bson::from(Vector::Int8(vec![1])));
    repo.store.write_txn(|txn| repo.posts.insert(txn, broken))?;
    drop(repo);
    assert!(Repo::open(path, "model").is_err());
    {
        let maintenance = Repo::open_maintenance(path)?;
        assert!(maintenance.verify().is_err());
        maintenance.replace_vectors(&entry)?;
        maintenance.posts.drop_text_index(TEXT_INDEX)?;
        assert!(!maintenance.healthy());
        assert!(
            maintenance
                .snapshot()
                .lexical(&Filter::default(), "body", "cobalt", 1)
                .is_err()
        );
    }
    assert!(Repo::open(path, "model").is_err());
    Repo::open_maintenance(path)?.reindex()?;
    Repo::open(path, "model")?.verify()?;
    Ok(())
}

#[test]
fn stalled_index_does_not_hide_or_replay_a_committed_write() -> Result<()> {
    let dir = tempdir()?;
    Repo::init(dir.path(), "model")?;
    let repo = Repo::open(dir.path(), "model")?;
    let original = entry("a", 0);
    assert!(repo.put(&original, None, None)?);
    repo.await_text()?;
    let index = repo.posts.text_index(TEXT_INDEX)?;
    // Simulate an overdue ticket using the next sequence. No worker sleeps,
    // fabricated engine errors or global test hooks are needed.
    let unreached = index.ticket(index.progress()?.accepted_sequence + 1)?;
    let fence = TextIndexFence::new([unreached])?;
    *repo.pending_text.lock().unwrap() =
        Some((Instant::now() - std::time::Duration::from_secs(60), fence));
    assert!(!repo.healthy());
    let error = repo
        .snapshot()
        .lexical(&Filter::default(), "body", "cobalt", 1)
        .unwrap_err();
    assert!(
        failure_detail(&error)
            .unwrap()
            .contains("Text search is unavailable")
    );
    assert!(
        repo.put(&edit(original.clone(), "copper"), Some(0), None)
            .is_err()
    );
    assert!(repo.delete("a").is_err());
    assert_eq!(repo.snapshot().get("a")?.unwrap().post, original.post);
    repo.reindex()?;
    assert!(repo.healthy());
    assert_eq!(
        repo.snapshot()
            .lexical(&Filter::default(), "body", "cobalt", 1)?[0]
            .0,
        "a"
    );
    Ok(())
}

#[test]
fn wal_storage_failure_disables_writes_and_recovery_reconciles_the_edit() -> Result<()> {
    use std::io::ErrorKind;
    use tinykitten_store::engine::test_hooks::{FaultPoint, with_fault_hook};
    let dir = tempdir()?;
    let path = dir.path();
    Repo::init(path, "model")?;
    let original = entry("a", 0);
    let changed = edit(original.clone(), "sapphire");
    {
        let repo = Repo::open(path, "model")?;
        assert!(repo.put(&original, None, None)?);
        assert!(repo.healthy());
        let target = repo.store.engine().path().to_owned();
        // Fail just after sync, when the client cannot infer the outcome.
        // Scope the fault to this database even when other tests run in parallel.
        let error = with_fault_hook(
            move |point, path| {
                if path == target && point == FaultPoint::WalAfterSync {
                    return Err(std::io::Error::from(ErrorKind::StorageFull).into());
                }
                Ok(())
            },
            || repo.put(&changed, Some(0), None),
        )
        .unwrap_err();
        let Some(TinyKittenError::DurabilityIndeterminate { diagnostic_id, .. }) =
            error.downcast_ref::<TinyKittenError>()
        else {
            anyhow::bail!("{error}")
        };
        assert!(failure_detail(&error).unwrap().contains("Do not retry"));
        assert!(!repo.healthy());
        for error in [
            repo.put(&entry("b", 1), None, None).unwrap_err(),
            repo.delete("a").unwrap_err(),
            repo.record(&Event::default()).unwrap_err(),
        ] {
            assert!(
                matches!(error.downcast_ref::<TinyKittenError>(),
                Some(TinyKittenError::WritesDisabled { diagnostic_id: id, .. }) if id == diagnostic_id),
                "{error}"
            );
        }
    }
    let repo = Repo::open(path, "model")?;
    assert!(repo.healthy());
    assert_eq!(repo.snapshot().count()?, 1);
    assert_eq!(repo.snapshot().get("a")?.unwrap().post, changed.post);
    assert!(repo.snapshot().events("")?.is_empty());
    repo.verify()
}

#[test]
fn live_owners_and_unrecognized_lock_files_are_respected() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path();
    Repo::init(path, "model")?;
    {
        let repo = Repo::open(path, "model")?;
        assert!(Repo::open_maintenance(path).is_err());
        assert!(repo.put(&entry("a", 0), None, None)?);
        repo.verify()?;
    }
    let lock = path.join("LOCK");
    std::fs::write(&lock, "unknown lock")?;
    assert!(Repo::open_maintenance(path).is_err());
    assert_eq!(std::fs::read_to_string(lock)?, "unknown lock");
    Ok(())
}

#[test]
fn crash_after_wal_sync_recovers_one_edit_and_its_text() -> Result<()> {
    // TigerKitten's crash harness exits the isolated process just after sync,
    // before BotTalk can receive the outcome of the edit or drop its handles.
    const CHILD: &str = "BOTTALK_TEST_CRASH_DB";
    if let Some(path) = std::env::var_os(CHILD) {
        let repo = Repo::open(path.as_ref(), "model")?;
        repo.put(&edit(entry("a", 0), "sapphire"), Some(0), None)?;
        anyhow::bail!("expected TigerKitten to interrupt the write");
    }
    let dir = tempdir()?;
    let path = dir.path();
    Repo::init(path, "model")?;
    {
        let repo = Repo::open(path, "model")?;
        assert!(repo.put(&entry("a", 0), None, None)?);
        repo.verify()?;
    }
    let output = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "store::tests::crash_after_wal_sync_recovers_one_edit_and_its_text",
        ])
        .env(CHILD, path)
        .env("TINYKITTEN_CRASH_CHILD", "1")
        .env("TINYKITTEN_CRASH_FAULT", "WalAfterSync")
        .output()?;
    assert_eq!(output.status.code(), Some(99), "{output:?}");
    let repo = Repo::open(path, "model")?;
    let post = repo.snapshot().get("a")?.unwrap().post;
    assert_eq!(post.body, "sapphire");
    assert_eq!(post.update_history.len(), 1);
    assert_eq!(post.update_history[0].prior, json!({"body":"cobalt"}));
    let read = repo.snapshot();
    assert_eq!(
        read.lexical(&Filter::default(), "body", "sapphire", 1)?[0].0,
        "a"
    );
    assert!(
        read.lexical(&Filter::default(), "body", "cobalt", 1)?
            .is_empty()
    );
    drop(read);
    repo.verify()?;
    Ok(())
}
