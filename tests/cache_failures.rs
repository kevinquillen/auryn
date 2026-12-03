use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use auryn::cache::SessionCache;
use auryn::metadata::MetadataStore;
use auryn::models::{MessagePreview, ProviderKind, Role, Session};
use auryn::search::Filter;
use rusqlite::Connection;

fn session(path: &Path, title: &str) -> Session {
    Session {
        id: "codex:test".to_string(),
        provider: ProviderKind::Codex,
        provider_session_id: "test".to_string(),
        session_name: title.to_string(),
        project_path: None,
        date_began: None,
        date_last_used: None,
        message_count: 1,
        preview_messages: Vec::new(),
        source_path: path.to_path_buf(),
    }
}

struct CacheProcess(Child);

impl CacheProcess {
    fn start(test: &str, mode: &str, database: &Path, source: &Path, marker: &Path) -> Self {
        Self(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture", "--test-threads=1"])
                .env("AURYN_CACHE_TEST_CHILD", mode)
                .env("AURYN_CACHE_TEST_DATABASE", database)
                .env("AURYN_CACHE_TEST_SOURCE", source)
                .env("AURYN_CACHE_TEST_MARKER", marker)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    fn wait_ready(&mut self, marker: &Path) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !marker.is_file() {
            assert!(
                self.0.try_wait().unwrap().is_none(),
                "cache helper exited before acquiring its transaction"
            );
            assert!(
                Instant::now() < deadline,
                "cache helper did not acquire its transaction"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for CacheProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Coordinates a real second process at an uncommitted SQLite write transaction.
fn run_child() -> bool {
    let Some(mode) = std::env::var_os("AURYN_CACHE_TEST_CHILD") else {
        return false;
    };
    let database = PathBuf::from(std::env::var_os("AURYN_CACHE_TEST_DATABASE").unwrap());
    let source = PathBuf::from(std::env::var_os("AURYN_CACHE_TEST_SOURCE").unwrap());
    let marker = PathBuf::from(std::env::var_os("AURYN_CACHE_TEST_MARKER").unwrap());
    if mode == "metadata" {
        let mut store = MetadataStore::open(&database, "test".to_string()).unwrap();
        let mut refresh = store.begin_refresh().unwrap();
        for index in 0..300 {
            let mut staged = session(&source, "uncommitted metadata");
            staged.id = format!("codex:staged-{index}");
            refresh.push(&staged).unwrap();
        }
        fs::write(marker, "ready").unwrap();
        std::io::stdin().read_exact(&mut [0]).unwrap();
        return true;
    }
    let connection = Connection::open(&database).unwrap();
    connection
        .execute_batch("PRAGMA cache_size = 1; BEGIN IMMEDIATE;")
        .unwrap();
    if mode == "interrupt" {
        let mut uncommitted = session(&source, "uncommitted");
        uncommitted.preview_messages.push(MessagePreview {
            role: Role::User,
            content: "pending update".repeat(8192),
            timestamp: None,
        });
        connection
            .execute(
                "UPDATE session_cache_v1 SET session = ?1 WHERE scope = 'test'",
                [serde_json::to_string(&uncommitted).unwrap()],
            )
            .unwrap();
    }
    fs::write(marker, "ready").unwrap();
    std::io::stdin().read_exact(&mut [0]).unwrap();
    connection.execute_batch("ROLLBACK").unwrap();
    true
}

#[test]
fn write_contention_falls_back_to_scanning_and_recovers_after_release() {
    if run_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("cache/sessions.sqlite3");
    let source = dir.path().join("conversation.jsonl");
    let marker = dir.path().join("ready");
    fs::write(&source, "original").unwrap();
    let original = session(&source, "original");
    let mut cache = SessionCache::open(&database, "test".to_string()).unwrap();
    cache.parse(ProviderKind::Codex, &source, &[], || Some(original.clone()));
    cache.finish();
    assert!(cache.warning().is_none(), "{:?}", cache.warning());
    let mut blocker = CacheProcess::start(
        "write_contention_falls_back_to_scanning_and_recovers_after_release",
        "lock",
        &database,
        &source,
        &marker,
    );
    blocker.wait_ready(&marker);

    fs::write(&source, "updated conversation").unwrap();
    let updated = session(&source, "updated");
    assert_eq!(
        cache.parse(ProviderKind::Codex, &source, &[], || Some(updated.clone())),
        Some(updated.clone())
    );
    cache.finish();
    assert!(cache.warning().unwrap().contains("locked"));
    assert_eq!(
        cache.parse(ProviderKind::Codex, &source, &[], || Some(updated.clone())),
        Some(updated.clone())
    );
    assert_eq!(fs::read_to_string(&source).unwrap(), "updated conversation");
    blocker.0.stdin.as_mut().unwrap().write_all(b"x").unwrap();
    assert!(blocker.0.wait().unwrap().success());

    let mut cache = SessionCache::open(&database, "test".to_string()).unwrap();
    assert_eq!(cache.load().unwrap(), vec![original]);
    cache.parse(ProviderKind::Codex, &source, &[], || Some(updated.clone()));
    cache.finish();
    assert!(cache.warning().is_none(), "{:?}", cache.warning());
    assert_eq!(cache.load().unwrap(), vec![updated]);
}

#[test]
fn terminated_writer_recovers_the_last_committed_snapshot() {
    if run_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("cache/sessions.sqlite3");
    let source = dir.path().join("conversation.jsonl");
    let marker = dir.path().join("ready");
    fs::write(&source, "original").unwrap();
    let original = session(&source, "original");
    let mut cache = SessionCache::open(&database, "test".to_string()).unwrap();
    cache.parse(ProviderKind::Codex, &source, &[], || Some(original.clone()));
    cache.finish();
    assert!(cache.warning().is_none(), "{:?}", cache.warning());
    drop(cache);
    let mut writer = CacheProcess::start(
        "terminated_writer_recovers_the_last_committed_snapshot",
        "interrupt",
        &database,
        &source,
        &marker,
    );
    writer.wait_ready(&marker);
    let mut journal = database.as_os_str().to_os_string();
    journal.push("-journal");
    assert!(Path::new(&journal).is_file());
    writer.0.kill().unwrap();
    assert!(!writer.0.wait().unwrap().success());

    let mut cache = SessionCache::open(&database, "test".to_string()).unwrap();
    assert_eq!(cache.load().unwrap(), vec![original.clone()]);
    assert_eq!(
        cache.parse(ProviderKind::Codex, &source, &[], || panic!(
            "committed cache entry was lost"
        )),
        Some(original)
    );
    let connection = Connection::open(&database).unwrap();
    assert_eq!(
        connection
            .query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    assert_eq!(fs::read_to_string(&source).unwrap(), "original");

    fs::write(&source, "new conversation after recovery").unwrap();
    let updated = session(&source, "after recovery");
    cache.parse(ProviderKind::Codex, &source, &[], || Some(updated.clone()));
    cache.finish();
    assert!(cache.warning().is_none(), "{:?}", cache.warning());
    assert_eq!(cache.load().unwrap(), vec![updated]);
}

#[test]
fn terminated_metadata_refresh_keeps_the_last_published_snapshot() {
    if run_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("cache/sessions.sqlite3");
    let source = dir.path().join("conversation.jsonl");
    let marker = dir.path().join("ready");
    fs::write(&source, "original conversation").unwrap();
    let mut store = MetadataStore::open(&database, "test".to_string()).unwrap();
    let mut refresh = store.begin_refresh().unwrap();
    refresh.push(&session(&source, "original")).unwrap();
    refresh.publish().unwrap();
    let before = store.snapshot().unwrap();
    drop(store);
    let mut writer = CacheProcess::start(
        "terminated_metadata_refresh_keeps_the_last_published_snapshot",
        "metadata",
        &database,
        &source,
        &marker,
    );
    writer.wait_ready(&marker);
    writer.0.kill().unwrap();
    assert!(!writer.0.wait().unwrap().success());
    let store = MetadataStore::open(&database, "test".to_string()).unwrap();
    assert_eq!(store.snapshot().unwrap(), before);
    assert_eq!(store.count(&Filter::none()).unwrap(), 1);
    assert_eq!(
        store.page(&Filter::none(), 10, 0).unwrap()[0].session_name,
        "original"
    );
    assert_eq!(fs::read_to_string(source).unwrap(), "original conversation");
}
