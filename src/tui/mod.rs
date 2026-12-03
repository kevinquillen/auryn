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
pub mod view;

use std::process::Command;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Duration;

use ratatui::DefaultTerminal;
use ratatui::crossterm::event as term_event;

use crate::app::App;
use crate::errors::Result;
use event::Action;
use indexer::{IndexEvent, Indexer};
use state::TuiState;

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
    terminal.draw(|frame| view::render(frame, state))?;
    let mut indexer = Some(Indexer::start(
        app.config().clone(),
        crate::paths::cache_file().ok(),
    )?);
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
        if dirty {
            terminal.draw(|frame| view::render(frame, state))?;
            dirty = false;
        }

        if term_event::poll(poll_timeout)? {
            let event = term_event::read()?;
            let term_event::Event::Key(key) = event else {
                dirty = matches!(event, term_event::Event::Resize(_, _));
                continue;
            };
            dirty = true;
            match event::handle_key(state, key) {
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
                        indexer = Some(Indexer::start(
                            app.config().clone(),
                            crate::paths::cache_file().ok(),
                        )?);
                        state.set_status("Refreshing conversations...");
                    } else {
                        state.set_status("Indexing conversations...");
                    }
                }
                Action::None => {}
            }
        }
    }
}

struct IndexUpdate {
    changed: bool,
    finished: bool,
    pending: bool,
}

/// Coalesces queued results while bounding each turn so keyboard input stays responsive.
fn apply_index_updates(receiver: &Receiver<IndexEvent>, state: &mut TuiState) -> IndexUpdate {
    let mut snapshot = None;
    let mut sessions = Vec::new();
    let mut status = None;
    let mut update = IndexUpdate {
        changed: false,
        finished: false,
        pending: true,
    };
    for _ in 0..4 {
        match receiver.try_recv() {
            Ok(IndexEvent::Snapshot(cached)) => {
                if !cached.is_empty() {
                    snapshot = Some(cached);
                }
            }
            Ok(IndexEvent::Batch(mut batch)) => sessions.append(&mut batch),
            Ok(IndexEvent::Complete(outcome, warning)) => {
                snapshot = Some(outcome.sessions);
                sessions.clear();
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
    if let Some(snapshot) = snapshot {
        state.set_sessions(snapshot);
        update.changed = true;
    }
    if !sessions.is_empty() {
        state.merge_sessions(sessions);
        update.changed = true;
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
    use crate::app::ScanOutcome;
    use crate::config::AppConfig;
    use crate::providers::{Provider, fake::FakeProvider};
    use std::sync::mpsc::channel;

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
    fn completion_supersedes_queued_results_including_when_no_sessions_remain() {
        let sessions = FakeProvider::new(None).scan(&AppConfig::default()).unwrap();
        let (sender, receiver) = channel();
        sender.send(IndexEvent::Snapshot(sessions.clone())).unwrap();
        sender.send(IndexEvent::Batch(sessions)).unwrap();
        sender
            .send(IndexEvent::Complete(
                ScanOutcome {
                    sessions: Vec::new(),
                    errors: Vec::new(),
                },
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
