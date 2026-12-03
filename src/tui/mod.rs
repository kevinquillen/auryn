//! Terminal user interface.
//!
//! This module owns the interactive loop and terminal lifecycle; all decision
//! logic lives in the testable submodules: [`state`] (interface state),
//! [`event`] (key handling), [`commands`] (slash commands), and [`view`]
//! (rendering). The loop indexes in the background, redraws on events, and
//! returns the id of a session to resume (or `None` to just exit) so the caller
//! performs the actual provider hand-off.

pub mod commands;
pub mod event;
mod indexer;
pub mod state;
pub mod summary;
pub mod view;

use std::process::Command;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Duration;

use ratatui::DefaultTerminal;
use ratatui::crossterm::event as term_event;

use crate::app::App;
use crate::errors::Result;
use crate::models::SessionMetadata;
use crate::summary::GroupBy;
use event::Action;
use indexer::{IndexEvent, Indexer};
use state::TuiState;
use summary::{Input as SummaryInput, Outcome as SummaryOutcome, Worker as SummaryWorker};

/// Launches the interface, runs until the user quits or chooses to resume, and
/// restores the terminal. Returns the resume command for the chosen session
/// (built from the already-scanned session, with no re-scan), or `None`.
pub fn run(app: &App) -> Result<Option<Command>> {
    let mut state = TuiState::new(Vec::new());
    state.set_status("Indexing conversations...");
    let mut terminal = ratatui::init();
    let result = run_loop(&mut terminal, app, &mut state);
    ratatui::restore();
    result
}

/// The redraw-and-handle loop. Returns the resume command, or `None`.
fn run_loop(
    terminal: &mut DefaultTerminal,
    app: &App,
    state: &mut TuiState,
) -> Result<Option<Command>> {
    draw(terminal, state)?;
    state.begin_scan();
    let mut indexer = Some(Indexer::start(
        app.config().clone(),
        crate::paths::cache_file().ok(),
    )?);
    let mut summary_job = None;
    let mut dirty = false;
    loop {
        let mut poll_timeout = Duration::from_millis(50);
        if let Some(worker) = &indexer {
            let update = apply_index_updates(&worker.receiver, state);
            dirty |= update.changed;
            if update.finished {
                indexer = None;
            } else if update.pending {
                poll_timeout = Duration::ZERO;
            }
        }
        dirty |= apply_summary_updates(&mut summary_job, app, state);
        if dirty {
            draw(terminal, state)?;
            dirty = false;
        }

        if term_event::poll(poll_timeout)? {
            let event = term_event::read()?;
            let term_event::Event::Key(key) = event else {
                dirty = matches!(event, term_event::Event::Resize(_, _));
                continue;
            };
            dirty = true;
            let action = event::handle_key(state, key);
            if state.summary().is_none() {
                summary_job = None;
            }
            match action {
                Action::Quit => return Ok(None),
                Action::Resume(session_id) => {
                    // Build the command from the session already in hand; no
                    // need to re-scan providers to find it again.
                    if let Some(session) = state.session_by_id(&session_id) {
                        return Ok(Some(app.resume_command_for(session)?));
                    }
                }
                Action::Refresh => {
                    if indexer.is_none() {
                        state.begin_scan();
                        indexer = Some(Indexer::start(
                            app.config().clone(),
                            crate::paths::cache_file().ok(),
                        )?);
                        state.set_status("Refreshing conversations...");
                    } else {
                        state.set_status("Indexing conversations...");
                    }
                }
                Action::Summarize(group) => {
                    drop(summary_job.take());
                    summary_job = start_summary(app, state, group, false);
                }
                Action::None => {}
            }
        }
    }
}

fn draw(terminal: &mut DefaultTerminal, state: &mut TuiState) -> std::io::Result<()> {
    terminal.draw(|frame| {
        state.summary_page_size(view::summary_rows(frame.area()));
        view::render(frame, state);
    })?;
    Ok(())
}

struct SummaryJob {
    request: u64,
    worker: SummaryWorker,
}

fn start_summary(
    app: &App,
    state: &mut TuiState,
    group: GroupBy,
    loaded: bool,
) -> Option<SummaryJob> {
    let request = state.open_summary(group, loaded);
    let indexed = if !loaded && app.config().cache_enabled {
        state.indexed_revision().and_then(|revision| {
            Some((
                crate::paths::cache_file().ok()?,
                app.cache_scope().ok()?,
                revision,
            ))
        })
    } else {
        None
    };
    let input = if let Some((path, scope, revision)) = indexed {
        SummaryInput::Indexed {
            path,
            scope,
            revision,
            ids: state
                .visible_sessions()
                .map(|session| session.id.clone())
                .collect(),
        }
    } else {
        SummaryInput::Loaded(
            state
                .visible_sessions()
                .map(SessionMetadata::from)
                .collect(),
        )
    };
    state.set_status("Building work summary...");
    match SummaryWorker::start(input, state.filter().clone(), group) {
        Ok(worker) => Some(SummaryJob { request, worker }),
        Err(error) => {
            state.complete_summary(request, Err(error.to_string()));
            None
        }
    }
}

fn apply_summary_updates(job: &mut Option<SummaryJob>, app: &App, state: &mut TuiState) -> bool {
    let Some(active) = job.as_ref() else {
        return false;
    };
    let request = active.request;
    if state
        .summary()
        .is_none_or(|summary| summary.request != request)
    {
        *job = None;
        return false;
    }
    match active.worker.receiver.try_recv() {
        Ok(SummaryOutcome::Ready(report)) => {
            *job = None;
            let changed = state.complete_summary(request, Ok(report));
            if changed {
                state.set_status("Work summary ready; Esc returns to sessions");
            }
            changed
        }
        Ok(SummaryOutcome::UseLoaded) => {
            let group = state
                .summary()
                .map(|summary| summary.group())
                .unwrap_or_default();
            *job = None;
            *job = start_summary(app, state, group, true);
            true
        }
        Ok(SummaryOutcome::Failed(error)) => {
            *job = None;
            state.complete_summary(request, Err(error))
        }
        Err(TryRecvError::Disconnected) => {
            *job = None;
            state.complete_summary(
                request,
                Err("Summary stopped unexpectedly; press S to retry".to_string()),
            )
        }
        Err(TryRecvError::Empty) => false,
    }
}

struct IndexUpdate {
    changed: bool,
    finished: bool,
    pending: bool,
}

/// Coalesces queued results while bounding each turn so keyboard input stays responsive.
fn apply_index_updates(receiver: &Receiver<IndexEvent>, state: &mut TuiState) -> IndexUpdate {
    let mut cached = Vec::new();
    let mut sessions = Vec::new();
    let mut status = None;
    let mut completed = false;
    let mut revision = None;
    let mut incomplete = false;
    let mut update = IndexUpdate {
        changed: false,
        finished: false,
        pending: true,
    };
    for _ in 0..4 {
        match receiver.try_recv() {
            Ok(IndexEvent::Cached(mut batch)) => cached.append(&mut batch),
            Ok(IndexEvent::Batch(mut batch)) => sessions.append(&mut batch),
            Ok(IndexEvent::Complete(outcome, warning, published_revision)) => {
                completed = true;
                revision = published_revision;
                incomplete = !outcome.errors.is_empty();
                let message = if outcome.errors.is_empty() {
                    "Session index up to date".to_string()
                } else {
                    format!(
                        "{} provider(s) failed to scan; results may be incomplete",
                        outcome.errors.len()
                    )
                };
                status = Some(match warning {
                    Some(warning) => format!("{message}; {warning}"),
                    None => message,
                });
                update.finished = true;
                update.pending = false;
                break;
            }
            Err(TryRecvError::Disconnected) => {
                state.scan_completed(None, true);
                status = Some("Indexing stopped unexpectedly; refresh to retry".to_string());
                update.finished = true;
                update.pending = false;
                break;
            }
            Err(TryRecvError::Empty) => {
                update.pending = false;
                break;
            }
        }
    }
    if !cached.is_empty() {
        state.merge_cached_sessions(cached);
        update.changed = true;
    }
    if !sessions.is_empty() {
        state.merge_scanned_sessions(sessions);
        update.changed = true;
    }
    if completed {
        state.finish_scan();
        state.scan_completed(revision, incomplete);
    }
    if let Some(status) = status {
        state.set_status(status);
        update.changed = true;
    }
    update
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::ScanSummary;
    use crate::config::AppConfig;
    use crate::providers::{Provider, fake::FakeProvider};
    use std::sync::mpsc::channel;

    fn finish_summary(job: &mut Option<SummaryJob>, app: &App, state: &mut TuiState) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while job.is_some() {
            apply_summary_updates(job, app, state);
            assert!(
                std::time::Instant::now() < deadline,
                "summary did not complete"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn unavailable_saved_index_falls_back_once_and_closed_views_stay_closed() {
        let app = App::with_config(AppConfig {
            cache_enabled: false,
            ..AppConfig::default()
        });
        let rows = FakeProvider::new(None).scan(app.config()).unwrap();
        let mut state = TuiState::new(rows);
        let request = state.open_summary(GroupBy::Provider, false);
        let dir = tempfile::tempdir().unwrap();
        let worker = SummaryWorker::start(
            SummaryInput::Indexed {
                path: dir.path().join("missing.sqlite3"),
                scope: "test".to_string(),
                revision: 1,
                ids: Vec::new(),
            },
            state.filter().clone(),
            GroupBy::Provider,
        )
        .unwrap();
        let mut job = Some(SummaryJob { request, worker });
        finish_summary(&mut job, &app, &mut state);
        let summary = state.summary().unwrap();
        assert!(summary.context.fallback);
        assert_eq!(summary.group(), GroupBy::Provider);
        assert_eq!(
            summary.report().unwrap().totals.counts.session_count,
            state.visible_count() as u64
        );
        let mut job = start_summary(&app, &mut state, GroupBy::Day, false);
        state.close_summary();
        assert!(!apply_summary_updates(&mut job, &app, &mut state));
        assert!(job.is_none());
        assert!(state.summary().is_none());
    }

    #[test]
    fn queued_batches_are_applied_together_without_waiting_between_them() {
        let template = FakeProvider::new(None)
            .scan(&AppConfig::default())
            .unwrap()
            .remove(0);
        let (sender, receiver) = channel();
        for index in 0..5 {
            let mut session = template.clone();
            session.id = format!("fake:{index}");
            sender.send(IndexEvent::Batch(vec![session])).unwrap();
        }
        let mut state = TuiState::new(Vec::new());
        let update = apply_index_updates(&receiver, &mut state);
        assert!(update.changed);
        assert!(update.pending);
        assert!(!update.finished);
        assert_eq!(state.total_count(), 4);
        let update = apply_index_updates(&receiver, &mut state);
        assert!(update.changed);
        assert!(!update.pending);
        assert!(!update.finished);
        assert_eq!(state.total_count(), 5);
    }

    #[test]
    fn completion_removes_cached_results_not_confirmed_by_the_scan() {
        let sessions = FakeProvider::new(None).scan(&AppConfig::default()).unwrap();
        let (sender, receiver) = channel();
        sender.send(IndexEvent::Cached(sessions.clone())).unwrap();
        sender
            .send(IndexEvent::Complete(
                ScanSummary {
                    session_count: 0,
                    errors: Vec::new(),
                },
                None,
                None,
            ))
            .unwrap();
        let mut state = TuiState::new(Vec::new());
        let update = apply_index_updates(&receiver, &mut state);
        assert!(update.changed);
        assert!(update.finished);
        assert!(!update.pending);
        assert_eq!(state.total_count(), 0);
        assert_eq!(state.status(), Some("Session index up to date"));
    }
}
