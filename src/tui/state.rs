//! Interactive state for the TUI, decoupled from rendering and terminal I/O.
//!
//! [`TuiState`] owns the scanned sessions, the active filter, the current
//! selection, and the independently-tracked preview scroll offset. Every state
//! transition is a plain method so the behavior the spec cares about --
//! selection movement, preview updates, search mode, and independent preview
//! scrolling -- is unit-testable without a real terminal.

use std::collections::{HashMap, HashSet};

use super::summary::{Context, SummaryState};
use crate::models::{ProviderKind, Session};
use crate::providers::{SessionGroup, prefer_session, session_group};
use crate::search::{Filter, SearchIndex};
use crate::summary::{GroupBy, Report};

/// Number of sessions shown per page in the list view.
pub const PAGE_SIZE: usize = 25;

/// Input mode the interface is currently in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Navigating the session list and issuing single-key actions.
    Normal,
    /// Editing the `/` command line.
    Command,
}

/// All mutable interface state.
#[derive(Debug, Clone)]
pub struct TuiState {
    /// Every scanned session, unfiltered, in recency order.
    sessions: Vec<Session>,
    search_index: SearchIndex,
    confirmed_ids: HashSet<String>,
    confirmed_groups: HashSet<SessionGroup>,
    /// Indices into `sessions` that pass the active filter, in display order.
    visible: Vec<usize>,
    /// Selected position within `visible` (not into `sessions`).
    selected: usize,
    /// Preview vertical scroll offset, tracked independently of selection.
    preview_scroll: u16,
    mode: Mode,
    /// Text of the `/` command line while in [`Mode::Command`].
    input: String,
    filter: Filter,
    status: Option<String>,
    show_help: bool,
    show_details: bool,
    summary: Option<SummaryState>,
    summary_request: u64,
    data_revision: u64,
    indexing: bool,
    scan_incomplete: bool,
    published_revision: Option<i64>,
}

#[derive(Clone, Copy)]
enum Merge {
    Replace,
    Cached,
    Scanned,
}

impl TuiState {
    /// Builds initial state from a scanned session list.
    pub fn new(sessions: Vec<Session>) -> Self {
        let mut state = TuiState {
            search_index: SearchIndex::new(&sessions),
            confirmed_ids: HashSet::new(),
            confirmed_groups: HashSet::new(),
            sessions,
            visible: Vec::new(),
            selected: 0,
            preview_scroll: 0,
            mode: Mode::Normal,
            input: String::new(),
            filter: Filter::none(),
            status: None,
            show_help: false,
            show_details: false,
            summary: None,
            summary_request: 0,
            data_revision: 0,
            indexing: false,
            scan_incomplete: false,
            published_revision: None,
        };
        state.recompute_visible();
        state
    }

    /// Replaces the session list (e.g. after a refresh), preserving the current
    /// filter and keeping the selection on the same session id when possible.
    pub fn set_sessions(&mut self, sessions: Vec<Session>) {
        self.data_revision = self.data_revision.wrapping_add(1);
        self.published_revision = None;
        let previous_id = self.selected_session().map(|s| s.id.clone());
        let previous_scroll = self.preview_scroll;
        self.search_index.replace(&self.sessions, &sessions);
        self.sessions = sessions;
        self.recompute_visible();
        if let Some(id) = previous_id
            && let Some(pos) = self.visible.iter().position(|&i| self.sessions[i].id == id)
        {
            self.selected = pos;
            self.preview_scroll = previous_scroll;
        }
    }

    /// Starts a refresh while retaining the existing sessions until reconciled.
    pub(super) fn begin_scan(&mut self) {
        self.indexing = true;
        self.scan_incomplete = false;
        self.published_revision = None;
        self.confirmed_ids.clear();
        self.confirmed_groups.clear();
    }

    /// Removes provisional results that the completed scan did not confirm.
    pub(super) fn finish_scan(&mut self) {
        self.indexing = false;
        let previous_id = self.selected_session().map(|s| s.id.clone());
        let previous_scroll = self.preview_scroll;
        let before = self.sessions.len();
        self.sessions.retain(|s| self.confirmed_ids.contains(&s.id));
        if before != self.sessions.len() {
            self.finish_merge(previous_id, previous_scroll);
        }
        self.confirmed_ids.clear();
        self.confirmed_groups.clear();
    }

    /// Merges indexing batches without interrupting selection or preview scrolling.
    pub fn merge_sessions(&mut self, sessions: Vec<Session>) {
        self.merge(sessions, Merge::Replace);
    }

    pub(super) fn merge_cached_sessions(&mut self, sessions: Vec<Session>) {
        self.merge(sessions, Merge::Cached);
    }

    pub(super) fn merge_scanned_sessions(&mut self, sessions: Vec<Session>) {
        self.merge(sessions, Merge::Scanned);
    }

    fn merge(&mut self, sessions: Vec<Session>, mode: Merge) {
        let previous_id = self.selected_session().map(|s| s.id.clone());
        let previous_scroll = self.preview_scroll;
        let mut changed = false;
        if matches!(mode, Merge::Scanned) {
            let mut refreshed_groups = HashMap::new();
            for session in &sessions {
                if let Some(group) = session_group(session)
                    && self.confirmed_groups.insert(group.clone())
                {
                    refreshed_groups.insert(group, session.id.as_str());
                }
            }
            if !refreshed_groups.is_empty() {
                let before = self.sessions.len();
                self.sessions.retain(|session| {
                    session_group(session)
                        .and_then(|group| refreshed_groups.get(&group))
                        .is_none_or(|id| session.id == *id)
                });
                changed = before != self.sessions.len();
            }
        }
        let mut positions: HashMap<String, usize> = self
            .sessions
            .iter()
            .enumerate()
            .map(|(index, session)| (session.id.clone(), index))
            .collect();
        for session in sessions {
            let replace = match mode {
                Merge::Replace => true,
                Merge::Cached => false,
                Merge::Scanned => self.confirmed_ids.insert(session.id.clone()),
            };
            if let Some(&index) = positions.get(&session.id) {
                if self.sessions[index] != session
                    && (replace || prefer_session(&session, &self.sessions[index]))
                {
                    self.search_index
                        .update(Some(&self.sessions[index]), &session);
                    self.sessions[index] = session;
                    changed = true;
                }
            } else {
                self.search_index.update(None, &session);
                positions.insert(session.id.clone(), self.sessions.len());
                self.sessions.push(session);
                changed = true;
            }
        }
        if changed {
            crate::app::App::normalize_sessions(&mut self.sessions);
            self.finish_merge(previous_id, previous_scroll);
        }
    }

    fn finish_merge(&mut self, previous_id: Option<String>, previous_scroll: u16) {
        self.data_revision = self.data_revision.wrapping_add(1);
        self.published_revision = None;
        self.search_index.retain(&self.sessions);
        self.recompute_visible();
        if let Some(id) = previous_id
            && let Some(pos) = self.visible.iter().position(|&i| self.sessions[i].id == id)
        {
            self.selected = pos;
            self.preview_scroll = previous_scroll;
        }
    }

    /// Recomputes the visible set from the current filter and clamps selection.
    /// Visible sessions are ranked best-match-first when a text query is active.
    fn recompute_visible(&mut self) {
        self.visible = self.search_index.rank_indices(&self.sessions, &self.filter);
        if self.selected >= self.visible.len() {
            self.selected = self.visible.len().saturating_sub(1);
        }
        self.preview_scroll = 0;
    }

    // --- Read accessors used by the view ------------------------------------

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn summary(&self) -> Option<&SummaryState> {
        self.summary.as_ref()
    }

    pub fn summary_changed(&self) -> bool {
        self.summary
            .as_ref()
            .is_some_and(|summary| summary.context.data_revision != self.data_revision)
    }

    pub fn close_summary(&mut self) {
        self.summary = None;
    }

    pub(super) fn open_summary(&mut self, group: GroupBy, fallback: bool) -> u64 {
        self.summary_request = self.summary_request.wrapping_add(1);
        let partial = if self.indexing {
            Some("Indexing was in progress; this snapshot may be incomplete.")
        } else if self.scan_incomplete {
            Some("The last scan was incomplete; this snapshot may be incomplete.")
        } else {
            None
        };
        self.summary = Some(SummaryState::new(
            self.summary_request,
            group,
            Context {
                matched: self.visible_count(),
                filter: self.filter.clone(),
                captured_at: chrono::Utc::now(),
                data_revision: self.data_revision,
                partial,
                fallback,
            },
        ));
        self.summary_request
    }

    pub(super) fn complete_summary(
        &mut self,
        request: u64,
        result: Result<Box<Report>, String>,
    ) -> bool {
        if let Some(summary) = &mut self.summary
            && summary.request == request
        {
            summary.complete(result);
            return true;
        }
        false
    }

    pub(super) fn scan_completed(&mut self, revision: Option<i64>, incomplete: bool) {
        self.indexing = false;
        self.scan_incomplete = incomplete;
        self.published_revision = revision;
    }

    pub(super) fn indexed_revision(&self) -> Option<i64> {
        self.published_revision
    }

    pub(super) fn summary_page_size(&mut self, rows: usize) {
        if let Some(summary) = &mut self.summary {
            summary.set_page_size(rows);
        }
    }

    pub(super) fn scroll_summary(&mut self, rows: usize, down: bool) {
        if let Some(summary) = &mut self.summary {
            if down {
                summary.scroll_down(rows);
            } else {
                summary.scroll_up(rows);
            }
        }
    }

    pub(super) fn summary_first(&mut self) {
        if let Some(summary) = &mut self.summary {
            summary.first();
        }
    }
    pub(super) fn summary_last(&mut self) {
        if let Some(summary) = &mut self.summary {
            summary.last();
        }
    }

    pub fn input(&self) -> &str {
        &self.input
    }

    pub fn filter(&self) -> &Filter {
        &self.filter
    }

    pub fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }

    pub fn show_help(&self) -> bool {
        self.show_help
    }

    pub fn show_details(&self) -> bool {
        self.show_details
    }

    pub fn preview_scroll(&self) -> u16 {
        self.preview_scroll
    }

    /// The position of the selection within the visible list.
    pub fn selected_index(&self) -> usize {
        self.selected
    }

    /// The sessions currently visible under the active filter.
    pub fn visible_sessions(&self) -> impl Iterator<Item = &Session> {
        self.visible.iter().map(|&i| &self.sessions[i])
    }

    // --- Pagination ---------------------------------------------------------

    /// Zero-based index of the page the selection currently falls on. The page
    /// is derived from the selection so there is no separate page state to keep
    /// in sync as the selection or filter changes.
    pub fn current_page(&self) -> usize {
        self.selected / PAGE_SIZE
    }

    /// Total number of pages, always at least one even when nothing is visible.
    pub fn page_count(&self) -> usize {
        self.visible.len().div_ceil(PAGE_SIZE).max(1)
    }

    /// The selection's position within the current page, for row highlighting.
    pub fn selected_on_page(&self) -> usize {
        self.selected % PAGE_SIZE
    }

    /// The sessions on the current page, in display order.
    pub fn page_sessions(&self) -> impl Iterator<Item = &Session> {
        let start = self.current_page() * PAGE_SIZE;
        let end = (start + PAGE_SIZE).min(self.visible.len());
        self.visible[start..end].iter().map(|&i| &self.sessions[i])
    }

    /// Number of sessions visible under the active filter.
    pub fn visible_count(&self) -> usize {
        self.visible.len()
    }

    /// Total number of scanned sessions, ignoring the filter.
    pub fn total_count(&self) -> usize {
        self.sessions.len()
    }

    /// The currently selected session, if any are visible.
    pub fn selected_session(&self) -> Option<&Session> {
        self.visible.get(self.selected).map(|&i| &self.sessions[i])
    }

    /// Looks up an already-scanned session by its Auryn id, without re-scanning.
    pub fn session_by_id(&self, id: &str) -> Option<&Session> {
        self.sessions.iter().find(|s| s.id == id)
    }

    // --- Navigation ---------------------------------------------------------

    /// Moves the selection down by one, stopping at the last visible session.
    pub fn select_next(&mut self) {
        if self.visible.is_empty() {
            return;
        }
        if self.selected + 1 < self.visible.len() {
            self.selected += 1;
            self.preview_scroll = 0;
        }
    }

    /// Moves the selection up by one, stopping at the first visible session.
    pub fn select_previous(&mut self) {
        if self.selected > 0 {
            self.selected -= 1;
            self.preview_scroll = 0;
        }
    }

    /// Selects the first visible session.
    pub fn select_first(&mut self) {
        self.selected = 0;
        self.preview_scroll = 0;
    }

    /// Selects the last visible session.
    pub fn select_last(&mut self) {
        self.selected = self.visible.len().saturating_sub(1);
        self.preview_scroll = 0;
    }

    /// Moves the selection to the first session of the next page, clamping to
    /// the last session when already on the final page.
    pub fn next_page(&mut self) {
        if self.visible.is_empty() {
            return;
        }
        let start = (self.current_page() + 1) * PAGE_SIZE;
        self.selected = start.min(self.visible.len() - 1);
        self.preview_scroll = 0;
    }

    /// Moves the selection to the first session of the previous page, staying on
    /// the first page when already there.
    pub fn previous_page(&mut self) {
        self.selected = self.current_page().saturating_sub(1) * PAGE_SIZE;
        self.preview_scroll = 0;
    }

    /// Scrolls the preview down by `lines`, independently of selection.
    pub fn scroll_preview_down(&mut self, lines: u16) {
        self.preview_scroll = self.preview_scroll.saturating_add(lines);
    }

    /// Scrolls the preview up by `lines`, independently of selection.
    pub fn scroll_preview_up(&mut self, lines: u16) {
        self.preview_scroll = self.preview_scroll.saturating_sub(lines);
    }

    // --- Modes and overlays -------------------------------------------------

    /// Enters the `/` command line with an empty buffer.
    pub fn enter_command(&mut self) {
        self.mode = Mode::Command;
        self.input.clear();
        self.status = None;
    }

    /// Leaves the command line without executing it.
    pub fn cancel_command(&mut self) {
        self.mode = Mode::Normal;
        self.input.clear();
    }

    /// Appends a typed character to the command line.
    pub fn push_input(&mut self, c: char) {
        self.input.push(c);
    }

    /// Deletes the last character of the command line.
    pub fn pop_input(&mut self) {
        self.input.pop();
    }

    /// Toggles the help overlay.
    pub fn toggle_help(&mut self) {
        self.show_help = !self.show_help;
    }

    /// Dismisses the help overlay if shown; returns whether it was open.
    pub fn dismiss_help(&mut self) -> bool {
        let was_open = self.show_help;
        self.show_help = false;
        was_open
    }

    /// Toggles the expanded session-details view in the preview pane.
    pub fn toggle_details(&mut self) {
        self.show_details = !self.show_details;
    }

    /// Sets a transient status message shown in the footer area.
    pub fn set_status(&mut self, message: impl Into<String>) {
        self.status = Some(message.into());
    }

    // --- Filtering ----------------------------------------------------------

    /// Sets or clears the free-text portion of the filter and reapplies it.
    pub fn set_text_filter(&mut self, text: &str) {
        self.filter = self.filter.clone().with_text(text);
        self.recompute_visible();
    }

    /// Sets the provider restriction (or clears it with `None`) and reapplies.
    pub fn set_provider_filter(&mut self, provider: Option<ProviderKind>) {
        self.filter.provider = provider;
        self.recompute_visible();
    }

    /// Clears all active filters and reapplies.
    pub fn clear_filters(&mut self) {
        self.filter = Filter::none();
        self.recompute_visible();
    }

    /// Cycles the provider restriction through `None` followed by each provider
    /// that appears in the scanned sessions, in first-seen order.
    pub fn cycle_provider(&mut self) {
        let mut available: Vec<ProviderKind> = Vec::new();
        for session in &self.sessions {
            if !available.contains(&session.provider) {
                available.push(session.provider);
            }
        }
        // Sequence is: None, then each available provider.
        let current_pos = match self.filter.provider {
            None => 0,
            Some(p) => available.iter().position(|&a| a == p).map_or(0, |i| i + 1),
        };
        let next_pos = (current_pos + 1) % (available.len() + 1);
        let next = if next_pos == 0 {
            None
        } else {
            Some(available[next_pos - 1])
        };
        self.set_provider_filter(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_snapshots_track_partial_scans_and_reject_old_completions() {
        let mut state = sample();
        state.begin_scan();
        let first = state.open_summary(GroupBy::Day, false);
        assert!(state.summary().unwrap().context.partial.is_some());
        state.scan_completed(Some(3), false);
        let second = state.open_summary(GroupBy::Provider, false);
        assert!(state.summary().unwrap().context.partial.is_none());
        assert!(!state.complete_summary(first, Err("old failure".to_string())));
        assert!(state.summary().unwrap().loading());
        assert!(state.complete_summary(second, Err("current failure".to_string())));
        assert_eq!(state.summary().unwrap().error(), Some("current failure"));
        state.close_summary();
        assert!(!state.complete_summary(second, Err("late failure".to_string())));
        assert!(state.summary().is_none());
        state.scan_completed(None, true);
        state.open_summary(GroupBy::Day, false);
        assert!(state.summary().unwrap().context.partial.is_some());
    }
    use std::path::PathBuf;

    fn session(name: &str, provider: ProviderKind, content: &[&str]) -> Session {
        use crate::models::{MessagePreview, Role};
        Session {
            id: Session::make_id(provider, name),
            provider,
            provider_session_id: name.to_string(),
            session_name: name.to_string(),
            project_path: None,
            date_began: None,
            date_last_used: None,
            message_count: content.len(),
            preview_messages: content
                .iter()
                .map(|c| MessagePreview {
                    role: Role::User,
                    content: c.to_string(),
                    timestamp: None,
                })
                .collect(),
            source_path: PathBuf::from("/tmp/x"),
        }
    }

    fn sample() -> TuiState {
        TuiState::new(vec![
            session("Alpha Notes", ProviderKind::Claude, &["open tasks"]),
            session("Service Setup", ProviderKind::Codex, &["config defaults"]),
            session("Article Outline", ProviderKind::Gemini, &["five sections"]),
        ])
    }

    #[test]
    fn refresh_removes_stale_results_and_accepts_changes_with_older_dates() {
        let mut state = sample();
        state.begin_scan();
        let mut updated = state.sessions[1].clone();
        updated.date_last_used = chrono::DateTime::from_timestamp(100, 0);
        state.merge_cached_sessions(vec![updated.clone()]);
        updated.date_last_used = chrono::DateTime::from_timestamp(50, 0);
        updated.preview_messages[0].content = "replacement preview".to_string();
        state.set_text_filter("replacement");
        state.merge_scanned_sessions(vec![updated.clone()]);
        state.scroll_preview_down(4);
        state.finish_scan();
        assert_eq!(state.sessions, vec![updated]);
        assert_eq!(state.visible_count(), 1);
        assert_eq!(state.preview_scroll(), 4);
    }

    #[test]
    fn an_older_gemini_fork_survives_when_the_cached_winner_is_gone() {
        let mut older = session("older", ProviderKind::Gemini, &["older valid content"]);
        older.date_began = chrono::DateTime::from_timestamp(100, 0);
        older.date_last_used = chrono::DateTime::from_timestamp(200, 0);
        let mut newer = older.clone();
        newer.id = "gemini:newer".to_string();
        newer.date_last_used = chrono::DateTime::from_timestamp(300, 0);
        let mut state = TuiState::new(vec![newer]);
        state.begin_scan();
        state.merge_scanned_sessions(vec![older.clone()]);
        state.finish_scan();
        assert_eq!(state.sessions, vec![older]);
    }

    #[test]
    fn incremental_results_match_collecting_with_forks_and_duplicate_ids() {
        let mut original = session("original", ProviderKind::Gemini, &["original"]);
        original.date_began = chrono::DateTime::from_timestamp(100, 0);
        original.date_last_used = chrono::DateTime::from_timestamp(200, 0);
        let mut fork = original.clone();
        fork.id = "gemini:fork".to_string();
        fork.date_last_used = chrono::DateTime::from_timestamp(300, 0);
        let mut duplicate = session("duplicate", ProviderKind::Claude, &["old"]);
        duplicate.date_last_used = chrono::DateTime::from_timestamp(200, 0);
        let mut updated = duplicate.clone();
        updated.preview_messages[0].content = "new".to_string();
        updated.date_last_used = chrono::DateTime::from_timestamp(400, 0);
        for sessions in [
            vec![
                original.clone(),
                fork.clone(),
                duplicate.clone(),
                updated.clone(),
            ],
            vec![updated, duplicate, fork, original],
        ] {
            let mut expected = sessions.clone();
            crate::app::App::normalize_sessions(&mut expected);
            for size in 1..=sessions.len() {
                let mut state = sample();
                state.begin_scan();
                for batch in sessions.chunks(size) {
                    state.merge_scanned_sessions(batch.to_vec());
                }
                state.finish_scan();
                assert_eq!(state.sessions, expected);
            }
        }
    }

    #[test]
    fn starts_on_first_session() {
        let state = sample();
        assert_eq!(state.selected_index(), 0);
        assert_eq!(
            state.selected_session().unwrap().session_name,
            "Alpha Notes"
        );
        assert_eq!(state.visible_count(), 3);
    }

    #[test]
    fn selection_moves_and_clamps() {
        let mut state = sample();
        state.select_next();
        assert_eq!(
            state.selected_session().unwrap().session_name,
            "Service Setup"
        );
        state.select_next();
        state.select_next(); // already at last; should not overflow
        assert_eq!(
            state.selected_session().unwrap().session_name,
            "Article Outline"
        );
        state.select_previous();
        assert_eq!(
            state.selected_session().unwrap().session_name,
            "Service Setup"
        );
        state.select_first();
        assert_eq!(state.selected_index(), 0);
        state.select_last();
        assert_eq!(state.selected_index(), 2);
    }

    #[test]
    fn moving_selection_resets_preview_scroll() {
        let mut state = sample();
        state.scroll_preview_down(5);
        assert_eq!(state.preview_scroll(), 5);
        state.select_next();
        assert_eq!(state.preview_scroll(), 0);
    }

    #[test]
    fn preview_scrolls_independently_of_selection() {
        let mut state = sample();
        let before = state.selected_index();
        state.scroll_preview_down(3);
        state.scroll_preview_down(2);
        assert_eq!(state.preview_scroll(), 5);
        // Scrolling the preview must not move the table selection.
        assert_eq!(state.selected_index(), before);
        state.scroll_preview_up(10); // saturates at 0
        assert_eq!(state.preview_scroll(), 0);
    }

    #[test]
    fn pagination_splits_visible_into_pages_of_25() {
        let many: Vec<Session> = (0..60)
            .map(|i| session(&format!("Session {i}"), ProviderKind::Claude, &["x"]))
            .collect();
        let mut state = TuiState::new(many);
        assert_eq!(state.page_count(), 3);
        assert_eq!(state.current_page(), 0);
        assert_eq!(state.page_sessions().count(), 25);

        state.next_page();
        assert_eq!(state.current_page(), 1);
        assert_eq!(state.selected_index(), 25);
        assert_eq!(state.selected_on_page(), 0);
        assert_eq!(state.page_sessions().count(), 25);

        state.next_page();
        assert_eq!(state.current_page(), 2);
        assert_eq!(state.page_sessions().count(), 10);

        // Already on the last page; selection clamps to the final session.
        state.next_page();
        assert_eq!(state.current_page(), 2);
        assert_eq!(state.selected_index(), 59);

        state.previous_page();
        assert_eq!(state.current_page(), 1);
        assert_eq!(state.selected_index(), 25);
    }

    #[test]
    fn single_page_when_under_limit() {
        let state = sample();
        assert_eq!(state.page_count(), 1);
        assert_eq!(state.current_page(), 0);
        assert_eq!(state.page_sessions().count(), 3);
    }

    #[test]
    fn text_filter_narrows_visible_sessions() {
        let mut state = sample();
        state.set_text_filter("config");
        assert_eq!(state.visible_count(), 1);
        assert_eq!(
            state.selected_session().unwrap().session_name,
            "Service Setup"
        );
        state.clear_filters();
        assert_eq!(state.visible_count(), 3);
    }

    #[test]
    fn provider_filter_restricts_to_one_provider() {
        let mut state = sample();
        state.set_provider_filter(Some(ProviderKind::Gemini));
        assert_eq!(state.visible_count(), 1);
        assert_eq!(
            state.selected_session().unwrap().session_name,
            "Article Outline"
        );
    }

    #[test]
    fn cycling_provider_walks_none_then_each_available() {
        let mut state = sample();
        assert_eq!(state.filter().provider, None);
        state.cycle_provider();
        assert_eq!(state.filter().provider, Some(ProviderKind::Claude));
        state.cycle_provider();
        assert_eq!(state.filter().provider, Some(ProviderKind::Codex));
        state.cycle_provider();
        assert_eq!(state.filter().provider, Some(ProviderKind::Gemini));
        state.cycle_provider();
        assert_eq!(state.filter().provider, None);
    }

    #[test]
    fn refresh_preserves_selection_by_id() {
        let mut state = sample();
        state.select_next(); // Service Setup
        let id = state.selected_session().unwrap().id.clone();
        // Rescan returns the same sessions in a different order.
        state.set_sessions(vec![
            session("Article Outline", ProviderKind::Gemini, &[]),
            session("Service Setup", ProviderKind::Codex, &[]),
            session("Alpha Notes", ProviderKind::Claude, &[]),
        ]);
        assert_eq!(state.selected_session().unwrap().id, id);
    }

    #[test]
    fn indexing_batches_update_records_and_preserve_filter_selection_and_scroll() {
        let mut state = sample();
        state.set_provider_filter(Some(ProviderKind::Codex));
        state.scroll_preview_down(3);
        let mut updated = session("Service Setup", ProviderKind::Codex, &["updated preview"]);
        updated.message_count = 42;
        state.merge_sessions(vec![
            updated,
            session("Another session", ProviderKind::Claude, &[]),
        ]);
        assert_eq!(state.total_count(), 4);
        assert_eq!(state.visible_count(), 1);
        assert_eq!(state.selected_session().unwrap().message_count, 42);
        assert_eq!(state.preview_scroll(), 3);
        assert_eq!(state.filter().provider, Some(ProviderKind::Codex));
    }

    #[test]
    fn command_mode_edits_input_buffer() {
        let mut state = sample();
        state.enter_command();
        assert_eq!(state.mode(), Mode::Command);
        state.push_input('f');
        state.push_input('o');
        state.pop_input();
        assert_eq!(state.input(), "f");
        state.cancel_command();
        assert_eq!(state.mode(), Mode::Normal);
        assert_eq!(state.input(), "");
    }
}
