use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};

use auryn::app::App;
use auryn::cache::SessionCache;
use auryn::config::AppConfig;
use auryn::models::{ProviderKind, Session};
use auryn::providers::Provider;
use auryn::providers::claude::ClaudeProvider;
use auryn::providers::codex::CodexProvider;
use auryn::providers::copilot::CopilotProvider;
use auryn::providers::gemini::GeminiProvider;

fn sample(path: &Path) -> Session {
    Session {
        id: "codex:test".to_string(),
        provider: ProviderKind::Codex,
        provider_session_id: "test".to_string(),
        session_name: "Cached conversation".to_string(),
        project_path: None,
        date_began: None,
        date_last_used: None,
        message_count: 1,
        preview_messages: Vec::new(),
        source_path: path.to_path_buf(),
    }
}

fn fixtures(provider: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(provider)
}

#[test]
fn unchanged_sources_are_not_reparsed_after_reopening_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conversation.jsonl");
    fs::write(&path, "original").unwrap();
    let database = dir.path().join("cache/sessions.sqlite3");
    let mut cache = SessionCache::open(&database, "scope".to_string()).unwrap();
    let expected = sample(&path);
    assert_eq!(
        cache.parse(ProviderKind::Codex, &path, &[], || Some(expected.clone())),
        Some(expected.clone())
    );
    cache.finish();
    drop(cache);

    let mut cache = SessionCache::open(&database, "scope".to_string()).unwrap();
    assert_eq!(cache.load().unwrap(), vec![expected.clone()]);
    assert_eq!(
        cache.parse(ProviderKind::Codex, &path, &[], || panic!(
            "unchanged source was reparsed"
        )),
        Some(expected)
    );
}

#[test]
fn source_and_supporting_file_changes_invalidate_entries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conversation.jsonl");
    let sidecar = dir.path().join("workspace.yaml");
    fs::write(&path, "original").unwrap();
    let mut cache = SessionCache::open(
        &dir.path().join("cache/sessions.sqlite3"),
        "scope".to_string(),
    )
    .unwrap();
    let calls = Cell::new(0);
    let parse = || {
        calls.set(calls.get() + 1);
        Some(sample(&path))
    };
    for change in 0..4 {
        match change {
            1 => fs::write(&path, "changed conversation").unwrap(),
            2 => fs::write(&sidecar, "name: new metadata").unwrap(),
            3 => fs::remove_file(&sidecar).unwrap(),
            _ => {}
        }
        cache.parse(
            ProviderKind::Codex,
            &path,
            std::slice::from_ref(&sidecar),
            parse,
        );
        cache.finish();
    }
    assert_eq!(calls.get(), 4);
}

#[test]
fn entries_modified_during_parsing_are_not_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conversation.jsonl");
    fs::write(&path, "original").unwrap();
    let mut cache = SessionCache::open(
        &dir.path().join("cache/sessions.sqlite3"),
        "scope".to_string(),
    )
    .unwrap();
    cache.parse(ProviderKind::Codex, &path, &[], || {
        fs::write(&path, "appended while parsing").unwrap();
        Some(sample(&path))
    });
    cache.finish();
    assert!(cache.load().unwrap().is_empty());
}

#[test]
fn deleted_and_now_unparseable_sources_disappear_from_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conversation.jsonl");
    fs::write(&path, "original").unwrap();
    let mut cache = SessionCache::open(
        &dir.path().join("cache/sessions.sqlite3"),
        "scope".to_string(),
    )
    .unwrap();
    cache.parse(ProviderKind::Codex, &path, &[], || Some(sample(&path)));
    cache.finish();
    fs::write(&path, "no longer parseable").unwrap();
    assert!(
        cache
            .parse(ProviderKind::Codex, &path, &[], || None)
            .is_none()
    );
    cache.finish();
    assert!(cache.load().unwrap().is_empty());
    assert!(
        cache
            .parse(ProviderKind::Codex, &path, &[], || panic!(
                "unchanged invalid file was reparsed"
            ))
            .is_none()
    );
    fs::remove_file(&path).unwrap();
    cache.finish();
    assert!(cache.load().unwrap().is_empty());
}

#[test]
fn scopes_isolate_settings_and_resolved_provider_roots() {
    let mut config = AppConfig::default();
    let original = App::with_config(config.clone()).cache_scope().unwrap();
    config.preview_turns = 1;
    assert_ne!(
        original,
        App::with_config(config.clone()).cache_scope().unwrap()
    );
    config = AppConfig::default();
    config.providers.codex.root = Some(PathBuf::from("/different/root"));
    assert_ne!(original, App::with_config(config).cache_scope().unwrap());

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("conversation.jsonl");
    fs::write(&source, "original").unwrap();
    let database = dir.path().join("cache/sessions.sqlite3");
    let mut cache = SessionCache::open(&database, original).unwrap();
    cache.parse(ProviderKind::Codex, &source, &[], || Some(sample(&source)));
    cache.finish();
    let other = SessionCache::open(&database, "another scope".to_string()).unwrap();
    assert!(other.load().unwrap().is_empty());
}

#[test]
fn corrupt_databases_and_rows_recover_without_losing_source_files() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("sessions.sqlite3");
    fs::write(&database, "invalid sqlite database").unwrap();
    let mut cache = SessionCache::open(&database, "scope".to_string()).unwrap();
    let path = dir.path().join("conversation.jsonl");
    fs::write(&path, "original").unwrap();
    cache.parse(ProviderKind::Codex, &path, &[], || Some(sample(&path)));
    cache.finish();
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute("UPDATE session_cache_v1 SET session = 'broken json'", [])
        .unwrap();
    assert!(cache.load().unwrap().is_empty());
    assert_eq!(
        cache.parse(ProviderKind::Codex, &path, &[], || Some(sample(&path))),
        Some(sample(&path))
    );
    cache.finish();
    assert_eq!(cache.load().unwrap().len(), 1);
    assert_eq!(fs::read_to_string(path).unwrap(), "original");
}

#[test]
fn cached_scans_match_uncached_results_for_every_real_provider() {
    let providers: Vec<Box<dyn Provider>> = vec![
        Box::new(ClaudeProvider::new(Some(fixtures("claude")))),
        Box::new(CodexProvider::new(Some(fixtures("codex")))),
        Box::new(GeminiProvider::new(Some(fixtures("gemini")))),
        Box::new(CopilotProvider::new(Some(fixtures("copilot")))),
    ];
    let dir = tempfile::tempdir().unwrap();
    let mut cache =
        SessionCache::open(&dir.path().join("sessions.sqlite3"), "scope".to_string()).unwrap();
    let config = AppConfig::default();
    for provider in providers {
        let mut expected = provider.scan(&config).unwrap();
        expected.sort_by(|a, b| a.id.cmp(&b.id));
        for _ in 0..2 {
            let mut actual = provider.scan_cached(&config, &mut cache).unwrap();
            actual.sort_by(|a, b| a.id.cmp(&b.id));
            assert_eq!(actual, expected);
            cache.finish();
        }
    }
}

#[test]
fn copilot_workspace_updates_refresh_cached_titles() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("sessions/test");
    fs::create_dir_all(&session).unwrap();
    fs::copy(
        fixtures("copilot").join("11111111-1111-1111-1111-111111111111/events.jsonl"),
        session.join("events.jsonl"),
    )
    .unwrap();
    let provider = CopilotProvider::new(Some(dir.path().join("sessions")));
    let mut cache = SessionCache::open(
        &dir.path().join("cache/sessions.sqlite3"),
        "scope".to_string(),
    )
    .unwrap();
    let config = AppConfig::default();
    provider.scan_cached(&config, &mut cache).unwrap();
    cache.finish();
    fs::write(
        session.join("workspace.yaml"),
        "name: Updated workspace\ncwd: /updated/project\n",
    )
    .unwrap();
    let sessions = provider.scan_cached(&config, &mut cache).unwrap();
    assert_eq!(sessions[0].session_name, "Updated workspace");
    assert_eq!(
        sessions[0].project_path,
        Some(PathBuf::from("/updated/project"))
    );
}

#[test]
fn gemini_metadata_changes_during_scanning_do_not_persist_stale_project_paths() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("sessions/project");
    let chats = project.join("chats");
    fs::create_dir_all(&chats).unwrap();
    for (source, destination) in [
        (
            "alpha/chats/session-2026-06-10T17-32-14d31fca.jsonl",
            "session-alpha.jsonl",
        ),
        (
            "service/chats/session-2026-06-04T09-00-62dda76c.jsonl",
            "session-service.jsonl",
        ),
    ] {
        fs::copy(fixtures("gemini").join(source), chats.join(destination)).unwrap();
    }
    let metadata = project.join(".project_root");
    fs::write(&metadata, "/old/project").unwrap();
    let database = dir.path().join("cache/sessions.sqlite3");
    let mut cache = SessionCache::open(&database, "scope".to_string()).unwrap();
    let changed = Cell::new(false);
    cache.set_progress(|_| {
        if !changed.replace(true) {
            fs::write(&metadata, "/new/project").unwrap();
        }
    });
    let provider = GeminiProvider::new(Some(dir.path().join("sessions")));
    assert_eq!(
        provider
            .scan_cached(&AppConfig::default(), &mut cache)
            .unwrap()
            .len(),
        2
    );
    cache.finish();
    drop(cache);

    let mut cache = SessionCache::open(&database, "scope".to_string()).unwrap();
    for _ in 0..2 {
        let sessions = provider
            .scan_cached(&AppConfig::default(), &mut cache)
            .unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(
            sessions
                .iter()
                .all(|session| session.project_path.as_deref() == Some(Path::new("/new/project")))
        );
        cache.finish();
    }
}

#[test]
fn cancellation_stops_scanning_between_conversations() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let cancelled = Arc::new(AtomicBool::new(false));
    let progress_cancelled = Arc::clone(&cancelled);
    let mut cache = SessionCache::disabled();
    cache.set_cancellation(cancelled);
    cache.set_progress(move |_| progress_cancelled.store(true, Ordering::Relaxed));
    let provider = ClaudeProvider::new(Some(fixtures("claude")));
    let sessions = provider
        .scan_cached(&AppConfig::default(), &mut cache)
        .unwrap();
    assert_eq!(sessions.len(), 1);
}

#[cfg(unix)]
#[test]
fn cache_supports_symlinked_ancestor_directories() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    fs::create_dir(&real).unwrap();
    let alias = dir.path().join("alias");
    symlink(&real, &alias).unwrap();
    let database = alias.join("auryn/sessions.sqlite3");
    let source = real.join("conversation.jsonl");
    fs::write(&source, "original").unwrap();

    let mut cache = SessionCache::open(&database, "scope".to_string()).unwrap();
    cache.parse(ProviderKind::Codex, &source, &[], || Some(sample(&source)));
    cache.finish();
    assert!(cache.warning().is_none(), "{:?}", cache.warning());
    drop(cache);

    for path in [database, real.join("auryn/sessions.sqlite3")] {
        let cache = SessionCache::open(&path, "scope".to_string()).unwrap();
        assert_eq!(cache.load().unwrap(), vec![sample(&source)]);
    }
}

#[cfg(unix)]
#[test]
fn cache_permissions_are_private_and_links_are_rejected() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("cache/sessions.sqlite3");
    drop(SessionCache::open(&database, "scope".to_string()).unwrap());
    assert_eq!(
        fs::metadata(database.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&database).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let link = dir.path().join("linked.sqlite3");
    symlink(&database, &link).unwrap();
    assert!(SessionCache::open(&link, "scope".to_string()).is_err());
    fs::remove_file(&link).unwrap();
    fs::hard_link(&database, &link).unwrap();
    assert!(SessionCache::open(&link, "scope".to_string()).is_err());
    let directory_link = dir.path().join("linked-cache");
    symlink(database.parent().unwrap(), &directory_link).unwrap();
    assert!(
        SessionCache::open(&directory_link.join("other.sqlite3"), "scope".to_string()).is_err()
    );
}
