//! Background indexing with bounded delivery and cooperative cancellation.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use crate::app::{App, ScanSummary};
use crate::cache::SessionCache;
use crate::config::AppConfig;
use crate::metadata::MetadataStore;
use crate::models::Session;

pub(super) enum IndexEvent {
    Cached(Vec<Session>),
    Batch(Vec<Session>),
    Complete(ScanSummary, Option<String>, Option<i64>),
}

pub(super) struct Indexer {
    pub receiver: Receiver<IndexEvent>,
    cancelled: Arc<AtomicBool>,
}

impl Indexer {
    pub fn start(config: AppConfig, path: Option<PathBuf>) -> std::io::Result<Self> {
        let (sender, receiver) = sync_channel(4);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        thread::Builder::new()
            .name("auryn-indexer".to_string())
            .spawn(move || {
                let app = App::with_config(config);
                let mut warning = None;
                let mut cache = if app.config().cache_enabled {
                    match path
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("cache directory unavailable"))
                        .and_then(|path| SessionCache::open(path, app.cache_scope()?))
                    {
                        Ok(cache) => cache,
                        Err(error) => {
                            warning = Some(format!("Cache unavailable: {error}"));
                            SessionCache::disabled()
                        }
                    }
                } else {
                    SessionCache::disabled()
                };
                let mut metadata = if app.config().cache_enabled {
                    path.as_ref().and_then(|path| {
                        match app
                            .cache_scope()
                            .map_err(anyhow::Error::from)
                            .and_then(|scope| MetadataStore::open(path, scope))
                        {
                            Ok(store) => Some(store),
                            Err(error) => {
                                warning.get_or_insert_with(|| {
                                    format!("Session metadata unavailable: {error}")
                                });
                                None
                            }
                        }
                    })
                } else {
                    None
                };
                cache.set_cancellation(Arc::clone(&worker_cancelled));
                let mut batches = Batches::new(sender.clone(), Arc::clone(&worker_cancelled));
                if let Err(error) = cache.visit_cached(&mut |session| batches.push(session, true)) {
                    warning = Some(format!("Cache unavailable: {error}"));
                }
                batches.flush(true);
                let mut published_revision = None;
                let outcome = if let Some(store) = &mut metadata {
                    let (outcome, snapshot) =
                        app.index_sessions(&mut cache, store, &mut |session| {
                            batches.push(session, false)
                        });
                    match snapshot {
                        Ok(snapshot) => published_revision = Some(snapshot.revision),
                        Err(error) => {
                            warning.get_or_insert_with(|| {
                                format!("Session metadata unavailable: {error}")
                            });
                        }
                    }
                    outcome
                } else {
                    let outcome =
                        app.visit_sessions(&mut cache, &mut |session| batches.push(session, false));
                    if !cache.cancelled() {
                        cache.finish();
                    }
                    outcome
                };
                batches.flush(false);
                if worker_cancelled.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(error) = cache.warning() {
                    warning = Some(format!("Cache unavailable: {error}"));
                }
                let _ = sender.send(IndexEvent::Complete(outcome, warning, published_revision));
            })?;
        Ok(Self {
            receiver,
            cancelled,
        })
    }
}

const MAX_BATCH_SESSIONS: usize = 512;
const MAX_BATCH_BYTES: usize = 8 * 1024 * 1024;

struct Batches {
    sender: SyncSender<IndexEvent>,
    cancelled: Arc<AtomicBool>,
    sessions: Vec<Session>,
    bytes: usize,
    last_sent: Option<Instant>,
}

impl Batches {
    fn new(sender: SyncSender<IndexEvent>, cancelled: Arc<AtomicBool>) -> Self {
        Self {
            sender,
            cancelled,
            sessions: Vec::new(),
            bytes: 0,
            last_sent: None,
        }
    }

    fn push(&mut self, session: Session, cached: bool) {
        if self.cancelled.load(Ordering::Relaxed) {
            return;
        }
        let bytes = std::mem::size_of::<Session>()
            + session.id.len()
            + session.provider_session_id.len()
            + session.session_name.len()
            + session.source_path.as_os_str().len()
            + session
                .project_path
                .as_ref()
                .map_or(0, |p| p.as_os_str().len())
            + session
                .preview_messages
                .iter()
                .map(|m| std::mem::size_of_val(m) + m.content.len())
                .sum::<usize>();
        if self.bytes.saturating_add(bytes) > MAX_BATCH_BYTES {
            self.flush(cached);
        }
        self.bytes += bytes;
        self.sessions.push(session);
        if self.sessions.len() >= MAX_BATCH_SESSIONS
            || self.bytes >= MAX_BATCH_BYTES
            || self
                .last_sent
                .is_none_or(|time| time.elapsed() >= Duration::from_millis(100))
        {
            self.flush(cached);
        }
    }

    fn flush(&mut self, cached: bool) {
        if self.sessions.is_empty() {
            return;
        }
        let sessions = std::mem::take(&mut self.sessions);
        self.bytes = 0;
        let event = if cached {
            IndexEvent::Cached(sessions)
        } else {
            IndexEvent::Batch(sessions)
        };
        if self.sender.send(event).is_err() {
            self.cancelled.store(true, Ordering::Relaxed);
        }
        self.last_sent = Some(Instant::now());
    }
}

impl Drop for Indexer {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::ScanOutcome;
    use std::fs;

    fn config(root: PathBuf) -> AppConfig {
        let mut config = AppConfig::default();
        config.providers.claude.root = Some(root);
        config.providers.codex.enabled = false;
        config.providers.copilot.enabled = false;
        config.providers.gemini.enabled = false;
        config
    }

    fn fixtures() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude")
    }

    #[test]
    fn batches_bound_both_session_counts_and_preview_bytes() {
        let (sender, receiver) = sync_channel(4);
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut batches = Batches::new(sender, Arc::clone(&cancelled));
        let mut session = crate::providers::Provider::scan(
            &crate::providers::fake::FakeProvider::new(None),
            &AppConfig::default(),
        )
        .unwrap()
        .remove(0);
        batches.last_sent = Some(Instant::now());
        for _ in 0..MAX_BATCH_SESSIONS {
            batches.push(session.clone(), false);
        }
        let IndexEvent::Batch(batch) = receiver.try_recv().unwrap() else {
            panic!("expected parsed batch")
        };
        assert_eq!(batch.len(), MAX_BATCH_SESSIONS);
        session.preview_messages[0].content = "x".repeat(5 * 1024 * 1024);
        batches.push(session.clone(), true);
        batches.push(session, true);
        let IndexEvent::Cached(batch) = receiver.try_recv().unwrap() else {
            panic!("expected cached batch")
        };
        assert_eq!(batch.len(), 1);
        assert_eq!(batches.sessions.len(), 1);
        assert!(batches.bytes < MAX_BATCH_BYTES);
        drop(receiver);
        batches.flush(true);
        assert!(cancelled.load(Ordering::Relaxed));
    }

    fn complete(worker: &Indexer) -> (ScanOutcome, Option<String>, usize) {
        let mut batches = 0;
        let mut sessions = Vec::new();
        loop {
            match worker
                .receiver
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
            {
                IndexEvent::Complete(outcome, warning, _) => {
                    assert_eq!(outcome.session_count, sessions.len());
                    App::normalize_sessions(&mut sessions);
                    return (
                        ScanOutcome {
                            sessions,
                            errors: outcome.errors,
                        },
                        warning,
                        batches,
                    );
                }
                IndexEvent::Batch(mut batch) => {
                    batches += 1;
                    sessions.append(&mut batch);
                }
                IndexEvent::Cached(_) => {}
            }
        }
    }

    #[test]
    fn warm_start_delivers_cached_sessions_before_refresh_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        let config = config(fixtures());
        let worker = Indexer::start(config.clone(), Some(path.clone())).unwrap();
        let (cold, warning, _) = complete(&worker);
        assert!(warning.is_none(), "{warning:?}");
        let worker = Indexer::start(config, Some(path)).unwrap();
        let IndexEvent::Cached(cached) = worker
            .receiver
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
        else {
            panic!("cached results should arrive first");
        };
        assert_eq!(cached, cold.sessions[..cached.len()]);
        let (warm, warning, batches) = complete(&worker);
        assert!(warning.is_none(), "{warning:?}");
        assert_eq!(warm.sessions, cold.sessions);
        assert!(batches > 0);
    }

    #[test]
    fn background_indexing_publishes_queryable_metadata_without_a_second_scan() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        let config = config(fixtures());
        let scope = App::with_config(config.clone()).cache_scope().unwrap();
        let worker = Indexer::start(config, Some(path.clone())).unwrap();
        let (outcome, warning, _) = complete(&worker);
        assert!(warning.is_none(), "{warning:?}");
        let metadata = MetadataStore::open(&path, scope).unwrap();
        assert_eq!(
            metadata.snapshot().unwrap().unwrap().session_count,
            outcome.sessions.len()
        );
        assert_eq!(
            metadata
                .page(&crate::search::Filter::none(), 25, 0)
                .unwrap(),
            outcome
                .sessions
                .iter()
                .map(crate::models::SessionMetadata::from)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn unsupported_metadata_schema_preserves_progressive_session_loading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        drop(SessionCache::open(&path, "scope".to_string()).unwrap());
        rusqlite::Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", 100)
            .unwrap();
        let worker = Indexer::start(config(fixtures()), Some(path)).unwrap();
        let (outcome, warning, batches) = complete(&worker);
        assert_eq!(outcome.sessions.len(), 2);
        assert!(batches > 0);
        assert!(warning.unwrap().contains("metadata schema 100"));
    }

    #[test]
    fn unavailable_cache_falls_back_to_progressive_scanning() {
        let dir = tempfile::tempdir().unwrap();
        let worker = Indexer::start(config(fixtures()), Some(dir.path().to_path_buf())).unwrap();
        let (outcome, warning, batches) = complete(&worker);
        assert_eq!(outcome.sessions.len(), 2);
        assert!(warning.unwrap().contains("Cache unavailable"));
        assert!(batches > 0);
    }

    #[test]
    fn disabled_cache_does_not_open_or_modify_existing_storage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        fs::write(&path, "leave this file alone").unwrap();
        let mut config = config(fixtures());
        config.cache_enabled = false;
        let worker = Indexer::start(config, Some(path.clone())).unwrap();
        let (outcome, warning, _) = complete(&worker);
        assert_eq!(outcome.sessions.len(), 2);
        assert!(warning.is_none(), "{warning:?}");
        assert_eq!(fs::read_to_string(path).unwrap(), "leave this file alone");
    }

    #[test]
    fn large_scans_deliver_batches_before_completion() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        let fixture =
            fixtures().join("-home-dev-projects-widget/11111111-1111-1111-1111-111111111111.jsonl");
        let contents = fs::read_to_string(fixture).unwrap();
        for index in 0..400 {
            let id = format!("session-{index}");
            fs::write(
                project.join(format!("{id}.jsonl")),
                contents.replace("11111111-1111-1111-1111-111111111111", &id),
            )
            .unwrap();
        }
        let mut config = config(dir.path().to_path_buf());
        config.cache_enabled = false;
        let worker = Indexer::start(config, None).unwrap();
        let (outcome, warning, batches) = complete(&worker);
        assert_eq!(outcome.sessions.len(), 400);
        assert!(warning.is_none(), "{warning:?}");
        assert!(batches > 1);
    }
}
