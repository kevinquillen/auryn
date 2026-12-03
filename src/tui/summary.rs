//! Summary snapshots and cancellable report work, independent of terminal I/O.

use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{Receiver, sync_channel},
};

use anyhow::ensure;
use chrono::{DateTime, Utc};

use crate::metadata::MetadataStore;
use crate::models::SessionMetadata;
use crate::search::Filter;
use crate::summary::{GroupBy, Report, Selection};

#[derive(Debug, Clone)]
pub(super) struct Context {
    pub matched: usize,
    pub filter: Filter,
    pub captured_at: DateTime<Utc>,
    pub data_revision: u64,
    pub partial: Option<&'static str>,
    pub fallback: bool,
}

/// One requested summary, with scrolling independent of session and preview selection.
#[derive(Debug, Clone)]
pub struct SummaryState {
    pub(super) request: u64,
    pub(super) context: Context,
    group: GroupBy,
    result: Option<Result<Box<Report>, String>>,
    scroll: usize,
    page_size: usize,
}

impl SummaryState {
    pub(super) fn new(request: u64, group: GroupBy, context: Context) -> Self {
        Self {
            request,
            group,
            context,
            result: None,
            scroll: 0,
            page_size: 20,
        }
    }

    pub fn group(&self) -> GroupBy {
        self.group
    }
    pub fn loading(&self) -> bool {
        self.result.is_none()
    }
    pub fn scroll(&self) -> usize {
        self.scroll
    }
    pub fn page_size(&self) -> usize {
        self.page_size
    }
    pub fn report(&self) -> Option<&Report> {
        self.result.as_ref()?.as_ref().ok().map(Box::as_ref)
    }
    pub fn error(&self) -> Option<&str> {
        self.result.as_ref()?.as_ref().err().map(String::as_str)
    }

    pub(super) fn complete(&mut self, result: Result<Box<Report>, String>) {
        self.result = Some(result);
    }

    pub(super) fn set_page_size(&mut self, rows: usize) {
        self.page_size = rows.max(1);
        self.scroll = self.scroll.min(self.max_scroll());
    }

    pub(super) fn scroll_down(&mut self, rows: usize) {
        self.scroll = self.scroll.saturating_add(rows).min(self.max_scroll());
    }
    pub(super) fn scroll_up(&mut self, rows: usize) {
        self.scroll = self.scroll.saturating_sub(rows);
    }
    pub(super) fn first(&mut self) {
        self.scroll = 0;
    }
    pub(super) fn last(&mut self) {
        self.scroll = self.max_scroll();
    }

    fn max_scroll(&self) -> usize {
        self.report().map_or(0, |report| {
            report.buckets.len().saturating_sub(self.page_size)
        })
    }
}

pub(super) enum Input {
    Indexed {
        path: PathBuf,
        scope: String,
        revision: i64,
        ids: Vec<String>,
    },
    Loaded(Vec<SessionMetadata>),
}

pub(super) enum Outcome {
    Ready(Box<Report>),
    UseLoaded,
    Failed(String),
}

/// A single report job; dropping it cancels SQL work without joining its thread.
pub(super) struct Worker {
    pub receiver: Receiver<Outcome>,
    cancelled: Arc<AtomicBool>,
}

impl Worker {
    pub fn start(input: Input, filter: Filter, group: GroupBy) -> std::io::Result<Self> {
        let (sender, receiver) = sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        std::thread::Builder::new()
            .name("auryn-summary".to_string())
            .spawn(move || {
                let indexed = matches!(&input, Input::Indexed { .. });
                let result = build(input, filter, group, &worker_cancelled);
                if !worker_cancelled.load(Ordering::Relaxed) {
                    let outcome = match result {
                        Ok(report) => Outcome::Ready(Box::new(report)),
                        Err(_) if indexed => Outcome::UseLoaded,
                        Err(error) => Outcome::Failed(format!("{error:#}")),
                    };
                    let _ = sender.send(outcome);
                }
            })?;
        Ok(Self {
            receiver,
            cancelled,
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

fn build(
    input: Input,
    mut filter: Filter,
    group: GroupBy,
    cancelled: &Arc<AtomicBool>,
) -> anyhow::Result<Report> {
    ensure!(!cancelled.load(Ordering::Relaxed), "summary cancelled");
    let mut report = match input {
        Input::Indexed {
            path,
            scope,
            revision,
            ids,
        } => {
            ensure!(path.is_file(), "saved index is unavailable");
            let store = MetadataStore::open(&path, scope)?;
            install_cancellation(&store, cancelled)?;
            let report = Report::build_selected(
                &store,
                &filter,
                group,
                Selection {
                    ids: &ids,
                    revision,
                    cancelled,
                },
            )?;
            ensure!(
                report.totals.counts.session_count == ids.len() as u64,
                "saved index does not match the loaded results"
            );
            report
        }
        Input::Loaded(metadata) => {
            let expected = metadata.len();
            let mut store = MetadataStore::memory("tui-summary".to_string())?;
            install_cancellation(&store, cancelled)?;
            let mut refresh = store.begin_refresh()?;
            for row in metadata {
                ensure!(!cancelled.load(Ordering::Relaxed), "summary cancelled");
                refresh.push_metadata(row)?;
            }
            refresh.publish()?;
            filter.text = None;
            let report = Report::build(&store, &filter, group)?;
            ensure!(
                report.totals.counts.session_count == expected as u64,
                "metadata does not match the loaded results"
            );
            report
        }
    };
    report.cached = true;
    Ok(report)
}

fn install_cancellation(
    store: &MetadataStore,
    cancelled: &Arc<AtomicBool>,
) -> rusqlite::Result<()> {
    let cancelled = Arc::clone(cancelled);
    store
        .connection()
        .progress_handler(1000, Some(move || cancelled.load(Ordering::Relaxed)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{MessagePreview, ProviderKind, Role, Session};
    use crate::tui::state::TuiState;
    use std::time::Duration;

    fn sessions(count: usize) -> Vec<Session> {
        (0..count)
            .map(|index| {
                let provider = if index.is_multiple_of(2) {
                    ProviderKind::Claude
                } else {
                    ProviderKind::Codex
                };
                Session {
                    id: Session::make_id(provider, &index.to_string()),
                    provider,
                    provider_session_id: index.to_string(),
                    session_name: format!("Conversation {index}"),
                    project_path: Some(format!("/projects/group-{}", index % 10).into()),
                    date_began: None,
                    date_last_used: None,
                    message_count: index + 1,
                    preview_messages: vec![MessagePreview {
                        role: Role::User,
                        content: if index.is_multiple_of(3) {
                            "rarekeyword"
                        } else {
                            "ordinary"
                        }
                        .to_string(),
                        timestamp: None,
                    }],
                    source_path: format!("/sessions/{index}.jsonl").into(),
                }
            })
            .collect()
    }

    fn ready(worker: &Worker) -> Box<Report> {
        match worker
            .receiver
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
        {
            Outcome::Ready(report) => report,
            Outcome::Failed(error) => panic!("summary failed: {error}"),
            Outcome::UseLoaded => panic!("unexpected saved-index mismatch"),
        }
    }

    #[test]
    fn indexed_summaries_cover_all_fuzzy_matches_and_providers_beyond_the_first_page() {
        let rows = sessions(180);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache/sessions.sqlite3");
        let mut store = MetadataStore::open(&path, "test".to_string()).unwrap();
        let mut refresh = store.begin_refresh().unwrap();
        for row in &rows {
            refresh.push(row).unwrap();
        }
        let revision = refresh.publish().unwrap().revision;
        drop(store);
        let mut state = TuiState::new(rows);
        state.set_text_filter("rarekeyword");
        state.set_provider_filter(Some(ProviderKind::Codex));
        assert_eq!(state.visible_count(), 30);
        assert_eq!(state.page_sessions().count(), 25);
        let expected_messages: usize = state.visible_sessions().map(|s| s.message_count).sum();
        let worker = Worker::start(
            Input::Indexed {
                path,
                scope: "test".to_string(),
                revision,
                ids: state.visible_sessions().map(|s| s.id.clone()).collect(),
            },
            state.filter().clone(),
            GroupBy::Project,
        )
        .unwrap();
        let report = ready(&worker);
        assert_eq!(report.totals.counts.session_count, 30);
        assert_eq!(report.totals.counts.message_count, expected_messages as u64);
        assert_eq!(report.totals.counts.provider_count, 1);
    }

    #[test]
    fn loaded_metadata_preserves_the_same_text_selection() {
        let mut state = TuiState::new(sessions(60));
        state.set_text_filter("rarekeyword");
        let worker = Worker::start(
            Input::Loaded(
                state
                    .visible_sessions()
                    .map(SessionMetadata::from)
                    .collect(),
            ),
            state.filter().clone(),
            GroupBy::None,
        )
        .unwrap();
        let report = ready(&worker);
        assert_eq!(report.totals.counts.session_count, 20);
        assert_eq!(report.buckets.len(), 1);
    }

    #[test]
    fn changed_or_missing_saved_results_request_a_loaded_metadata_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache/sessions.sqlite3");
        let mut store = MetadataStore::open(&path, "test".to_string()).unwrap();
        let rows = sessions(2);
        let mut refresh = store.begin_refresh().unwrap();
        refresh.push(&rows[0]).unwrap();
        let revision = refresh.publish().unwrap().revision;
        for (revision, ids) in [
            (revision + 1, vec![rows[0].id.clone()]),
            (revision, vec![rows[1].id.clone()]),
        ] {
            let worker = Worker::start(
                Input::Indexed {
                    path: path.clone(),
                    scope: "test".to_string(),
                    revision,
                    ids,
                },
                Filter::none(),
                GroupBy::None,
            )
            .unwrap();
            assert!(matches!(
                worker
                    .receiver
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap(),
                Outcome::UseLoaded
            ));
        }
    }

    #[test]
    fn cancellation_interrupts_sql_and_dropping_a_job_sets_its_token() {
        let store = MetadataStore::memory("test".to_string()).unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        install_cancellation(&store, &cancelled).unwrap();
        let signal = Arc::clone(&cancelled);
        store
            .connection()
            .create_scalar_function(
                "cancel_summary",
                0,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                move |_| {
                    signal.store(true, Ordering::Relaxed);
                    Ok(0)
                },
            )
            .unwrap();
        let result = store.connection().query_row(
            "WITH RECURSIVE numbers(n) AS (VALUES(1) UNION ALL SELECT n + 1 FROM numbers WHERE n < 10000)
             SELECT SUM(n + cancel_summary()) FROM numbers", [], |row| row.get::<_, i64>(0),
        );
        assert!(
            matches!(result, Err(rusqlite::Error::SqliteFailure(error, _)) if error.code == rusqlite::ErrorCode::OperationInterrupted)
        );
        let worker =
            Worker::start(Input::Loaded(Vec::new()), Filter::none(), GroupBy::Day).unwrap();
        let token = Arc::clone(&worker.cancelled);
        drop(worker);
        assert!(token.load(Ordering::Relaxed));
        assert!(
            build(
                Input::Loaded(Vec::new()),
                Filter::none(),
                GroupBy::Day,
                &token
            )
            .is_err()
        );
    }

    #[test]
    fn scrolling_can_reach_large_reports_and_clamps_after_a_resize() {
        let report = ready(
            &Worker::start(
                Input::Loaded(sessions(1).iter().map(SessionMetadata::from).collect()),
                Filter::none(),
                GroupBy::Project,
            )
            .unwrap(),
        );
        let mut report = *report;
        report.buckets = vec![report.buckets[0].clone(); 70_000];
        let mut state = SummaryState::new(
            1,
            GroupBy::Project,
            Context {
                matched: 70_000,
                filter: Filter::none(),
                captured_at: Utc::now(),
                data_revision: 0,
                partial: None,
                fallback: false,
            },
        );
        state.complete(Ok(Box::new(report)));
        state.set_page_size(25);
        state.last();
        assert_eq!(state.scroll(), 69_975);
        state.scroll_down(usize::MAX);
        assert_eq!(state.scroll(), 69_975);
        state.set_page_size(50);
        assert_eq!(state.scroll(), 69_950);
        state.scroll_up(50);
        assert_eq!(state.scroll(), 69_900);
        state.first();
        state.scroll_up(1);
        assert_eq!(state.scroll(), 0);
    }
}
