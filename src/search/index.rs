//! Prepared search fields reused across interactive queries.

use std::collections::{HashMap, HashSet};

use crate::models::Session;

use super::Filter;

/// Searchable strings derived from a session without changing matching semantics.
#[derive(Debug, Clone)]
pub(super) struct SearchFields {
    pub metadata: String,
    pub content: String,
}

impl SearchFields {
    pub(super) fn new(session: &Session) -> Self {
        let mut metadata = format!(
            "{}\n{}\n{}",
            session.session_name,
            session.provider.display_name(),
            session.provider.as_str(),
        );
        if let Some(path) = &session.project_path {
            metadata.push('\n');
            metadata.push_str(&path.to_string_lossy());
        }
        let mut content = String::with_capacity(
            session
                .preview_messages
                .iter()
                .map(|message| message.content.len())
                .sum::<usize>()
                + session.preview_messages.len().saturating_sub(1),
        );
        for (index, message) in session.preview_messages.iter().enumerate() {
            if index > 0 {
                content.push('\n');
            }
            content.push_str(&message.content.to_lowercase());
        }
        Self { metadata, content }
    }
}

/// Retains prepared fields by session ID so recency changes do not misalign search results.
#[derive(Debug, Clone)]
pub(crate) struct SearchIndex {
    fields: HashMap<String, SearchFields>,
}

impl SearchIndex {
    pub(crate) fn new(sessions: &[Session]) -> Self {
        Self {
            fields: sessions
                .iter()
                .map(|session| (session.id.clone(), SearchFields::new(session)))
                .collect(),
        }
    }

    /// Reuses unchanged fields when an authoritative snapshot replaces the list.
    pub(crate) fn replace(&mut self, previous: &[Session], sessions: &[Session]) {
        let previous: HashMap<_, _> = previous
            .iter()
            .map(|session| (session.id.as_str(), session))
            .collect();
        for session in sessions {
            self.update(previous.get(session.id.as_str()).copied(), session);
        }
        self.retain(sessions);
    }

    /// Updates only the fields affected by incoming searchable content.
    pub(crate) fn update(&mut self, previous: Option<&Session>, session: &Session) {
        if previous.is_none_or(|previous| !same_search_fields(previous, session))
            || !self.fields.contains_key(&session.id)
        {
            self.fields
                .insert(session.id.clone(), SearchFields::new(session));
        }
    }

    /// Removes entries dropped by discovery, deduplication, or native list rules.
    pub(crate) fn retain(&mut self, sessions: &[Session]) {
        let ids: HashSet<_> = sessions.iter().map(|session| session.id.as_str()).collect();
        self.fields.retain(|id, _| ids.contains(id.as_str()));
    }

    pub(crate) fn rank_indices(&self, sessions: &[Session], filter: &Filter) -> Vec<usize> {
        filter.rank_indices_with(sessions, |session, query, matcher| {
            let fields = self
                .fields
                .get(&session.id)
                .expect("loaded sessions have prepared search fields");
            query.score(&fields.metadata, &fields.content, matcher)
        })
    }
}

fn same_search_fields(previous: &Session, session: &Session) -> bool {
    previous.provider == session.provider
        && previous.session_name == session.session_name
        && previous.project_path == session.project_path
        && previous
            .preview_messages
            .iter()
            .map(|message| &message.content)
            .eq(session
                .preview_messages
                .iter()
                .map(|message| &message.content))
}
