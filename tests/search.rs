use std::path::PathBuf;

use auryn::models::{MessagePreview, ProviderKind, Role, Session};
use auryn::search::Filter;
use auryn::tui::state::TuiState;

fn session(id: &str, title: &str, provider: ProviderKind, content: &str) -> Session {
    Session {
        id: Session::make_id(provider, id),
        provider,
        provider_session_id: id.to_string(),
        session_name: title.to_string(),
        project_path: None,
        date_began: None,
        date_last_used: None,
        message_count: 1,
        preview_messages: vec![MessagePreview {
            role: Role::User,
            content: content.to_string(),
            timestamp: None,
        }],
        source_path: PathBuf::from("/tmp/conversation.jsonl"),
    }
}

fn visible_ids(state: &TuiState) -> Vec<&str> {
    state
        .visible_sessions()
        .map(|session| session.id.as_str())
        .collect()
}

#[test]
fn prepared_and_one_shot_search_preserve_matching_and_ranking() {
    let sessions = vec![
        session(
            "a",
            "Drupal deployment",
            ProviderKind::Codex,
            "Review STAGING_ENV and db::index",
        ),
        session(
            "b",
            "Notes",
            ProviderKind::Claude,
            "Kubernetes QZ İSTANBUL ΟΣ",
        ),
        session("c", "Staging", ProviderKind::Copilot, "notes"),
        session("d", "Other", ProviderKind::Codex, "STAGING_ENV"),
    ];
    let mut state = TuiState::new(sessions.clone());
    let cases: &[(&str, &[&str])] = &[
        ("", &["codex:a", "claude:b", "copilot:c", "codex:d"]),
        (" \t ", &["codex:a", "claude:b", "copilot:c", "codex:d"]),
        ("drpl", &["codex:a"]),
        ("staging_env", &["codex:a", "codex:d"]),
        ("drpl staging_env", &["codex:a"]),
        ("QZ", &["claude:b"]),
        ("db::index", &["codex:a"]),
        ("İSTANBUL", &["claude:b"]),
        ("ΟΣ", &["claude:b"]),
        ("staging", &["copilot:c", "codex:a", "codex:d"]),
        ("missingterm", &[]),
    ];
    for (query, expected) in cases {
        state.set_text_filter(query);
        assert_eq!(
            visible_ids(&state),
            *expected,
            "interactive query: {query:?}"
        );
        let indices = Filter::none().with_text(*query).rank_indices(&sessions);
        let actual: Vec<_> = indices
            .iter()
            .map(|&index| sessions[index].id.as_str())
            .collect();
        assert_eq!(actual, *expected, "one-shot query: {query:?}");
    }
    state.set_text_filter("staging_env");
    state.set_provider_filter(Some(ProviderKind::Codex));
    assert_eq!(visible_ids(&state), ["codex:a", "codex:d"]);
    state.set_provider_filter(Some(ProviderKind::Claude));
    assert!(visible_ids(&state).is_empty());
    state.set_text_filter("");
    assert_eq!(visible_ids(&state), ["claude:b"]);
}

#[test]
fn snapshot_updates_refresh_titles_paths_and_previews_and_remove_deleted_sessions() {
    let mut original = session("a", "Legacy notes", ProviderKind::Codex, "oldpreview");
    original.project_path = Some(PathBuf::from("/work/legacyproject"));
    let mut state = TuiState::new(vec![original.clone()]);
    state.set_text_filter("legacyproject");
    assert_eq!(visible_ids(&state), ["codex:a"]);
    let mut updated = original;
    updated.session_name = "Modern work".to_string();
    updated.project_path = Some(PathBuf::from("/work/replacementproject"));
    updated.preview_messages[0].content = "newpreview".to_string();
    state.set_sessions(vec![updated]);
    for query in ["legacyproject", "legacy", "oldpreview"] {
        state.set_text_filter(query);
        assert!(visible_ids(&state).is_empty(), "stale query: {query}");
    }
    for query in ["modern", "replacementproject", "newpreview"] {
        state.set_text_filter(query);
        assert_eq!(visible_ids(&state), ["codex:a"], "updated query: {query}");
    }
    state.set_sessions(Vec::new());
    assert!(visible_ids(&state).is_empty());
    state.merge_sessions(vec![session(
        "a",
        "Recreated",
        ProviderKind::Codex,
        "recreatedpreview",
    )]);
    assert!(visible_ids(&state).is_empty());
    state.set_text_filter("recreatedpreview");
    assert_eq!(visible_ids(&state), ["codex:a"]);
}

#[test]
fn background_batches_reapply_active_search_and_preserve_selection_and_scroll() {
    let original = session("a", "Alpha", ProviderKind::Codex, "needle original");
    let mut state = TuiState::new(vec![original.clone()]);
    state.set_text_filter("needle");
    state.scroll_preview_down(3);
    let mut updated = original;
    updated.preview_messages[0].content = "needle updated".to_string();
    state.merge_sessions(vec![
        updated.clone(),
        session("b", "Beta", ProviderKind::Codex, "needle added"),
    ]);
    assert_eq!(visible_ids(&state), ["codex:a", "codex:b"]);
    assert_eq!(state.selected_session().unwrap().id, "codex:a");
    assert_eq!(state.preview_scroll(), 3);
    updated.preview_messages[0].content = "replacement".to_string();
    state.merge_sessions(vec![updated]);
    assert_eq!(visible_ids(&state), ["codex:b"]);
    state.set_text_filter("replacement");
    assert_eq!(visible_ids(&state), ["codex:a"]);
}

#[test]
fn equal_scores_follow_current_session_order_after_refresh() {
    let first = session("a", "First", ProviderKind::Codex, "unique_phrase");
    let second = session("b", "Second", ProviderKind::Claude, "unique_phrase");
    let mut state = TuiState::new(vec![first.clone(), second.clone()]);
    state.set_text_filter("unique_phrase");
    assert_eq!(visible_ids(&state), ["codex:a", "claude:b"]);
    state.set_sessions(vec![second, first]);
    assert_eq!(visible_ids(&state), ["claude:b", "codex:a"]);
    assert_eq!(state.selected_session().unwrap().id, "codex:a");
    state.set_text_filter("");
    assert_eq!(visible_ids(&state), ["claude:b", "codex:a"]);
}
