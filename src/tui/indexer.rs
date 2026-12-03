//! Background indexing with bounded delivery and cooperative cancellation.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use crate::app::{App, ScanOutcome};
use crate::cache::SessionCache;
use crate::config::AppConfig;
use crate::models::Session;

pub(super) enum IndexEvent {
    Snapshot(Vec<Session>),
    Batch(Vec<Session>),
    Complete(ScanOutcome, Option<String>),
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
                        .ok_or_else(|| anyhow::anyhow!("cache directory unavailable"))
                        .and_then(|path| SessionCache::open(&path, app.cache_scope()?))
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
                cache.set_cancellation(Arc::clone(&worker_cancelled));
                match cache.load() {
                    Ok(mut sessions) => {
                        App::normalize_sessions(&mut sessions);
                        if sender.send(IndexEvent::Snapshot(sessions)).is_err() {
                            return;
                        }
                    }
                    Err(error) => warning = Some(format!("Cache unavailable: {error}")),
                }
                let progress_sender = sender.clone();
                let progress_cancelled = Arc::clone(&worker_cancelled);
                let mut batch = Vec::new();
                let mut last_sent: Option<Instant> = None;
                cache.set_progress(move |session| {
                    batch.push(session.clone());
                    if batch.len() >= 64
                        || last_sent.is_none_or(|time| time.elapsed() >= Duration::from_millis(100))
                    {
                        if progress_sender
                            .send(IndexEvent::Batch(std::mem::take(&mut batch)))
                            .is_err()
                        {
                            progress_cancelled.store(true, Ordering::Relaxed);
                        }
                        last_sent = Some(Instant::now());
                    }
                });
                let outcome = app.scan_cached(&mut cache);
                if worker_cancelled.load(Ordering::Relaxed) {
                    return;
                }
                cache.finish();
                if let Some(error) = cache.warning() {
                    warning = Some(format!("Cache unavailable: {error}"));
                }
                let _ = sender.send(IndexEvent::Complete(outcome, warning));
            })?;
        Ok(Self {
            receiver,
            cancelled,
        })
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

    fn complete(worker: &Indexer) -> (ScanOutcome, Option<String>, usize) {
        let mut batches = 0;
        loop {
            match worker
                .receiver
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
            {
                IndexEvent::Complete(outcome, warning) => return (outcome, warning, batches),
                IndexEvent::Batch(_) => batches += 1,
                IndexEvent::Snapshot(_) => {}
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
        let IndexEvent::Snapshot(cached) = worker
            .receiver
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
        else {
            panic!("cached snapshot should arrive first");
        };
        assert_eq!(cached, cold.sessions);
        let (warm, warning, batches) = complete(&worker);
        assert!(warning.is_none(), "{warning:?}");
        assert_eq!(warm.sessions, cold.sessions);
        assert_eq!(batches, 0);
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
