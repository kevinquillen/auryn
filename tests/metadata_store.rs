use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use auryn::app::App;
use auryn::cache::SessionCache;
use auryn::config::AppConfig;
use auryn::metadata::MetadataStore;
use auryn::models::{DateField, ProviderKind, Session, SessionMetadata};
use auryn::providers::{Provider, fake::FakeProvider};
use auryn::search::Filter;

fn sample(id: &str, used: Option<i64>) -> Session {
    let mut session = FakeProvider::new(None)
        .scan(&AppConfig::default())
        .unwrap()
        .remove(0);
    session.id = id.to_string();
    session.provider_session_id = id.to_string();
    session.session_name = id.to_string();
    session.project_path = Some(PathBuf::from("/projects/widget"));
    session.date_began = None;
    session.date_last_used =
        used.map(|seconds| chrono::DateTime::from_timestamp(seconds, 0).unwrap());
    session
}

fn publish(store: &mut MetadataStore, sessions: &[Session]) {
    let mut refresh = store.begin_refresh().unwrap();
    for session in sessions {
        refresh.push(session).unwrap();
    }
    refresh.publish().unwrap();
}

fn fixture_config() -> AppConfig {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut config = AppConfig::default();
    config.providers.claude.root = Some(root.join("claude"));
    config.providers.codex.root = Some(root.join("codex"));
    config.providers.copilot.root = Some(root.join("copilot"));
    config.providers.gemini.root = Some(root.join("gemini"));
    config
}

#[test]
fn cold_and_warm_indexing_match_the_unified_provider_scan() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache/sessions.sqlite3");
    let app = App::with_config(fixture_config());
    let scope = app.cache_scope().unwrap();
    let expected: Vec<_> = app
        .scan_all()
        .sessions
        .iter()
        .map(SessionMetadata::from)
        .collect();
    let mut cache = SessionCache::open(&path, scope.clone()).unwrap();
    for revision in 1..=2 {
        let mut store = MetadataStore::open(&path, scope.clone()).unwrap();
        let (summary, snapshot) = app.index_sessions(&mut cache, &mut store, &mut |_| {});
        assert!(summary.errors.is_empty());
        let snapshot = snapshot.unwrap();
        assert_eq!(snapshot.revision, revision);
        assert_eq!(snapshot.session_count, expected.len());
        assert_eq!(store.page(&Filter::none(), 1000, 0).unwrap(), expected);
    }
}

#[test]
fn cancelled_indexing_preserves_the_previous_complete_snapshot() {
    let mut store = MetadataStore::memory("scope".to_string()).unwrap();
    let original = sample("original", Some(100));
    publish(&mut store, std::slice::from_ref(&original));
    let before = store.snapshot().unwrap();
    let app = App::with_config(fixture_config());
    let mut cache = SessionCache::disabled();
    let cancelled = Arc::new(AtomicBool::new(false));
    cache.set_cancellation(Arc::clone(&cancelled));
    let (_, snapshot) = app.index_sessions(&mut cache, &mut store, &mut |_| {
        cancelled.store(true, Ordering::Relaxed)
    });
    assert!(snapshot.is_err());
    assert_eq!(store.snapshot().unwrap(), before);
    assert_eq!(
        store.page(&Filter::none(), 10, 0).unwrap(),
        vec![SessionMetadata::from(&original)]
    );
}

#[test]
fn disabled_persistence_supports_the_same_metadata_queries_in_memory() {
    let mut config = fixture_config();
    config.cache_enabled = false;
    let app = App::with_config(config);
    let mut store = MetadataStore::memory(app.cache_scope().unwrap()).unwrap();
    let (summary, snapshot) =
        app.index_sessions(&mut SessionCache::disabled(), &mut store, &mut |_| {});
    assert!(summary.errors.is_empty());
    assert_eq!(
        snapshot.unwrap().session_count,
        app.scan_all().sessions.len()
    );
    assert_eq!(
        store
            .count(&Filter::none().with_provider(ProviderKind::Codex))
            .unwrap(),
        2
    );
}

#[test]
fn staging_is_private_and_an_abandoned_refresh_does_not_publish() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache/sessions.sqlite3");
    let mut store = MetadataStore::open(&path, "scope".to_string()).unwrap();
    publish(&mut store, &[sample("original", Some(100))]);
    let reader = MetadataStore::open(&path, "scope".to_string()).unwrap();
    let before = reader.snapshot().unwrap();
    let mut refresh = store.begin_refresh().unwrap();
    for index in 0..300 {
        refresh
            .push(&sample(&format!("new-{index}"), Some(200)))
            .unwrap();
    }
    assert_eq!(reader.snapshot().unwrap(), before);
    assert_eq!(
        reader.page(&Filter::none(), 10, 0).unwrap()[0].id,
        "original"
    );
    drop(refresh);
    assert_eq!(store.snapshot().unwrap(), before);
    let empty = store.begin_refresh().unwrap().publish().unwrap();
    assert_eq!(empty.session_count, 0);
    assert_eq!(reader.count(&Filter::none()).unwrap(), 0);
    assert_eq!(reader.snapshot().unwrap(), Some(empty));
}

#[test]
fn a_refresh_cannot_overwrite_a_snapshot_published_after_it_started() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache/sessions.sqlite3");
    let mut first = MetadataStore::open(&path, "scope".to_string()).unwrap();
    let mut second = MetadataStore::open(&path, "scope".to_string()).unwrap();
    let mut old = first.begin_refresh().unwrap();
    old.push(&sample("old", Some(100))).unwrap();
    publish(&mut second, &[sample("new", Some(200))]);
    assert!(
        old.publish()
            .unwrap_err()
            .to_string()
            .contains("another refresh")
    );
    assert_eq!(first.page(&Filter::none(), 10, 0).unwrap()[0].id, "new");
}

#[test]
fn changing_scope_replaces_obsolete_metadata_without_resetting_revision_guards() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache/sessions.sqlite3");
    let mut first = MetadataStore::open(&path, "first scope".to_string()).unwrap();
    let mut second = MetadataStore::open(&path, "second scope".to_string()).unwrap();
    let mut old = first.begin_refresh().unwrap();
    old.push(&sample("stale", Some(100))).unwrap();
    publish(&mut second, &[sample("current", Some(200))]);
    assert!(old.publish().is_err());
    assert_eq!(first.snapshot().unwrap(), None);
    assert_eq!(first.count(&Filter::none()).unwrap(), 0);
    publish(&mut first, &[sample("new scope", Some(300))]);
    assert_eq!(first.snapshot().unwrap().unwrap().revision, 2);
    assert_eq!(second.snapshot().unwrap(), None);
    assert_eq!(second.count(&Filter::none()).unwrap(), 0);
}

#[test]
fn unchanged_refreshes_do_not_rewrite_session_metadata_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache/sessions.sqlite3");
    let mut store = MetadataStore::open(&path, "scope".to_string()).unwrap();
    let session = sample("original", None);
    publish(&mut store, std::slice::from_ref(&session));
    rusqlite::Connection::open(&path).unwrap().execute_batch(
        "CREATE TRIGGER reject_updates BEFORE UPDATE ON session_metadata BEGIN SELECT RAISE(ABORT, 'unexpected rewrite'); END;
         CREATE TRIGGER reject_deletes BEFORE DELETE ON session_metadata BEGIN SELECT RAISE(ABORT, 'unexpected deletion'); END;",
    ).unwrap();
    publish(&mut store, &[session]);
    assert_eq!(store.snapshot().unwrap().unwrap().revision, 2);
    assert_eq!(store.count(&Filter::none()).unwrap(), 1);
}

#[test]
fn related_queries_share_a_snapshot_and_release_it_after_errors() {
    let mut store = MetadataStore::memory("scope".to_string()).unwrap();
    publish(&mut store, &[sample("original", None)]);
    store
        .read_snapshot(|reader, snapshot| {
            assert_eq!(
                snapshot.unwrap().session_count,
                reader.count(&Filter::none())?
            );
            assert_eq!(reader.page(&Filter::none(), 25, 0)?.len(), 1);
            Ok(())
        })
        .unwrap();
    let result: anyhow::Result<()> =
        store.read_snapshot(|_, _| Err(anyhow::anyhow!("report failed")));
    assert!(result.is_err());
    publish(&mut store, &[sample("next", None)]);
    store
        .read_snapshot(|reader, snapshot| {
            assert_eq!(snapshot.unwrap().revision, 2);
            assert_eq!(reader.page(&Filter::none(), 25, 0)?[0].id, "next");
            Ok(())
        })
        .unwrap();
}

#[test]
fn database_contention_preserves_the_completed_snapshot_and_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache/sessions.sqlite3");
    let mut store = MetadataStore::open(&path, "scope".to_string()).unwrap();
    publish(&mut store, &[sample("original", None)]);
    let before = store.snapshot().unwrap();
    let blocker = rusqlite::Connection::open(&path).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut refresh = store.begin_refresh().unwrap();
    refresh.push(&sample("replacement", None)).unwrap();
    assert!(refresh.publish().is_err());
    assert_eq!(store.snapshot().unwrap(), before);
    blocker.execute_batch("ROLLBACK").unwrap();
    publish(&mut store, &[sample("replacement", None)]);
    assert_eq!(
        store.page(&Filter::none(), 10, 0).unwrap()[0].id,
        "replacement"
    );
}

#[test]
fn a_failed_publication_rolls_back_rows_and_snapshot_metadata_together() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache/sessions.sqlite3");
    let mut store = MetadataStore::open(&path, "scope".to_string()).unwrap();
    publish(&mut store, &[sample("original", None)]);
    let before = store.snapshot().unwrap();
    rusqlite::Connection::open(&path).unwrap().execute_batch(
        "CREATE TRIGGER reject_metadata BEFORE INSERT ON session_metadata BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
    ).unwrap();
    let mut refresh = store.begin_refresh().unwrap();
    refresh.push(&sample("replacement", None)).unwrap();
    assert!(refresh.publish().is_err());
    assert_eq!(store.snapshot().unwrap(), before);
    assert_eq!(
        store.page(&Filter::none(), 10, 0).unwrap()[0].id,
        "original"
    );
}

#[test]
fn database_filters_agree_with_in_memory_filters_at_fractional_boundaries() {
    let mut sessions = Vec::new();
    for index in 0..40 {
        let mut session = sample(&format!("session-{index:02}"), None);
        session.provider = ProviderKind::all()[index % 5];
        session.project_path = match index % 3 {
            0 => Some(PathBuf::from("/projects/widget/./")),
            1 => Some(PathBuf::from("/projects/quote'_%")),
            _ => None,
        };
        session.date_began =
            (index % 4 != 0).then(|| chrono::DateTime::from_timestamp(-100, index as u32).unwrap());
        session.date_last_used =
            (index % 3 != 0).then(|| chrono::DateTime::from_timestamp(100, index as u32).unwrap());
        sessions.push(session);
    }
    let mut store = MetadataStore::memory("scope".to_string()).unwrap();
    publish(&mut store, &sessions);
    let all = store.page(&Filter::none(), 1000, 0).unwrap();
    for provider in [None, Some(ProviderKind::Claude), Some(ProviderKind::Gemini)] {
        for project in [
            None,
            Some(PathBuf::from("/projects/widget")),
            Some(PathBuf::from("/projects/quote'_%")),
        ] {
            for date_field in [DateField::LastUsed, DateField::Began] {
                for (since, until) in [
                    (None, None),
                    (Some((-100, 12)), Some((100, 20))),
                    (Some((100, 20)), Some((100, 21))),
                    (Some((200, 0)), Some((100, 0))),
                ] {
                    let filter = Filter {
                        provider,
                        project: project.clone(),
                        date_field,
                        since: since.map(|(s, n)| chrono::DateTime::from_timestamp(s, n).unwrap()),
                        until: until.map(|(s, n)| chrono::DateTime::from_timestamp(s, n).unwrap()),
                        ..Filter::none()
                    };
                    let expected: Vec<_> = all
                        .iter()
                        .filter(|s| filter.matches_metadata(s))
                        .cloned()
                        .collect();
                    assert_eq!(store.count(&filter).unwrap(), expected.len(), "{filter:?}");
                    assert_eq!(
                        store.page(&filter, 1000, 0).unwrap(),
                        expected,
                        "{filter:?}"
                    );
                    for session in &sessions {
                        assert_eq!(
                            filter.matches(session),
                            filter.matches_metadata(&SessionMetadata::from(session))
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn metadata_queries_do_not_read_preview_payloads_and_allow_early_exit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache/sessions.sqlite3");
    let mut store = MetadataStore::open(&path, "scope".to_string()).unwrap();
    let sessions: Vec<_> = (0..60)
        .map(|i| sample(&format!("session-{i:02}"), Some(i)))
        .collect();
    publish(&mut store, &sessions);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute("DROP TABLE session_cache_v1", [])
        .unwrap();
    assert_eq!(store.count(&Filter::none()).unwrap(), 60);
    let first = store.page(&Filter::none(), 25, 0).unwrap();
    let next = store.page(&Filter::none(), 25, 25).unwrap();
    assert_eq!(first[0].id, "session-59");
    assert_eq!(next[0].id, "session-34");
    let mut count = 0;
    store
        .visit(&Filter::none(), &mut |_| {
            count += 1;
            ControlFlow::Break(())
        })
        .unwrap();
    assert_eq!(count, 1);
    assert!(store.page(&Filter::none(), 1001, 0).is_err());
    assert!(store.count(&Filter::none().with_text("fuzzy")).is_err());
}

#[test]
fn additive_migration_reuses_the_existing_preview_cache_and_is_scope_isolated() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache/sessions.sqlite3");
    let source = dir.path().join("conversation.jsonl");
    std::fs::write(&source, "source contents").unwrap();
    let original = sample("original", Some(100));
    let mut cache = SessionCache::open(&path, "scope".to_string()).unwrap();
    cache.parse(ProviderKind::Fake, &source, &[], || Some(original.clone()));
    cache.finish();
    let mut store = MetadataStore::open(&path, "scope".to_string()).unwrap();
    assert_eq!(store.snapshot().unwrap(), None);
    assert_eq!(
        cache.parse(ProviderKind::Fake, &source, &[], || panic!(
            "migration invalidated previews"
        )),
        Some(original.clone())
    );
    publish(&mut store, &[original]);
    let other = MetadataStore::open(&path, "another scope".to_string()).unwrap();
    assert_eq!(other.snapshot().unwrap(), None);
    assert_eq!(other.count(&Filter::none()).unwrap(), 0);
    assert_eq!(store.count(&Filter::none()).unwrap(), 1);
    assert_eq!(std::fs::read_to_string(source).unwrap(), "source contents");
}

#[test]
fn metadata_storage_uses_the_existing_database_security_checks() {
    let dir = tempfile::tempdir().unwrap();
    assert!(MetadataStore::open(dir.path(), "scope".to_string()).is_err());
    let path = dir.path().join("cache/sessions.sqlite3");
    drop(MetadataStore::open(&path, "scope".to_string()).unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let link = path.parent().unwrap().join("linked.sqlite3");
        symlink(&path, &link).unwrap();
        assert!(MetadataStore::open(&link, "scope".to_string()).is_err());
    }
    assert!(path.is_file());
}
