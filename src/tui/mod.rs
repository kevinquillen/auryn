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
use std::sync::mpsc::TryRecvError;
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
        if let Some(worker) = &indexer {
            match worker.receiver.try_recv() {
                Ok(IndexEvent::Snapshot(sessions)) => {
                    if !sessions.is_empty() {
                        state.set_sessions(sessions);
                    }
                    dirty = true;
                }
                Ok(IndexEvent::Batch(sessions)) => {
                    state.merge_sessions(sessions);
                    dirty = true;
                }
                Ok(IndexEvent::Complete(outcome, warning)) => {
                    state.set_sessions(outcome.sessions);
                    let status = if outcome.errors.is_empty() {
                        "Session index up to date".to_string()
                    } else {
                        format!(
                            "{} provider(s) failed to scan; results may be incomplete",
                            outcome.errors.len()
                        )
                    };
                    state.set_status(match warning {
                        Some(warning) => format!("{status}; {warning}"),
                        None => status,
                    });
                    indexer = None;
                    dirty = true;
                }
                Err(TryRecvError::Disconnected) => {
                    state.set_status("Indexing stopped unexpectedly; refresh to retry");
                    indexer = None;
                    dirty = true;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if dirty {
            terminal.draw(|frame| view::render(frame, state))?;
            dirty = false;
        }

        if term_event::poll(Duration::from_millis(50))? {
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
