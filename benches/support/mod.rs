use std::path::PathBuf;
use std::sync::OnceLock;

use auryn::models::{MessagePreview, ProviderKind, Role, Session};

pub fn sessions(count: usize) -> Vec<Session> {
    (0..count).map(session).collect()
}

pub fn session(index: usize) -> Session {
    static PREVIEW: OnceLock<String> = OnceLock::new();
    let preview = PREVIEW.get_or_init(|| "The service uses Postgres migrations in the staging environment. CI runs cargo test before release. ".repeat(8));
    let provider = if index.is_multiple_of(2) {
        ProviderKind::Codex
    } else {
        ProviderKind::Claude
    };
    let native_id = format!("session-{index}");
    Session {
        id: Session::make_id(provider, &native_id),
        provider,
        provider_session_id: native_id,
        session_name: if index.is_multiple_of(5) {
            format!("Drupal service {index}")
        } else {
            format!("Session {index}")
        },
        project_path: Some(PathBuf::from(format!(
            "/work/projects/project-{}",
            index % 30
        ))),
        date_began: None,
        date_last_used: None,
        message_count: 100,
        preview_messages: (0..6)
            .map(|_| MessagePreview {
                role: Role::User,
                content: preview.clone(),
                timestamp: None,
            })
            .collect(),
        source_path: PathBuf::from(format!("/sessions/{index}.jsonl")),
    }
}
