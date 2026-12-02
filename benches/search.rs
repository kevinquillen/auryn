use std::hint::black_box;
use std::path::PathBuf;
use std::time::Instant;

use auryn::models::{MessagePreview, ProviderKind, Role, Session};
use auryn::search::Filter;
use auryn::tui::state::TuiState;

fn sessions(count: usize) -> Vec<Session> {
    let preview = "The service uses Postgres migrations in the staging environment. CI runs cargo test before release. ".repeat(8);
    (0..count)
        .map(|index| {
            let provider = if index % 2 == 0 {
                ProviderKind::Codex
            } else {
                ProviderKind::Claude
            };
            let native_id = format!("session-{index}");
            Session {
                id: Session::make_id(provider, &native_id),
                provider,
                provider_session_id: native_id,
                session_name: if index % 5 == 0 {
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
        })
        .collect()
}

fn main() {
    if cfg!(debug_assertions) {
        println!("Run cargo bench --bench search to measure optimized search.");
        return;
    }
    let count = std::env::var("AURYN_BENCH_SESSIONS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(10_000);
    let sessions = sessions(count);
    let preview_bytes: usize = sessions
        .iter()
        .flat_map(|session| &session.preview_messages)
        .map(|message| message.content.len())
        .sum();
    let indexed_sessions = sessions.clone();
    let started = Instant::now();
    let mut state = TuiState::new(indexed_sessions);
    let build = started.elapsed();
    let queries = [
        "drpl",
        "STAGING",
        "postgres CI",
        "service staging",
        "missingterm",
        "CI",
    ];
    for query in queries {
        let expected = Filter::none().with_text(query).rank_indices(&sessions);
        state.set_text_filter(query);
        assert!(
            state
                .visible_sessions()
                .map(|session| &session.id)
                .eq(expected.iter().map(|&index| &sessions[index].id)),
            "query results differ: {query}"
        );
    }
    let started = Instant::now();
    for _ in 0..5 {
        for query in queries {
            black_box(
                Filter::none()
                    .with_text(black_box(query))
                    .rank_indices(black_box(&sessions)),
            );
        }
    }
    let unprepared = started.elapsed();
    let started = Instant::now();
    for _ in 0..5 {
        for query in queries {
            state.set_text_filter(black_box(query));
            black_box(state.visible_count());
        }
    }
    let prepared = started.elapsed();
    println!(
        "Sessions: {count}; preview text: {:.1} MiB",
        preview_bytes as f64 / 1_048_576.0
    );
    println!(
        "Prepare interactive index: {:.2} ms",
        build.as_secs_f64() * 1000.0
    );
    println!(
        "Prepare fields per query: {:.2} ms/query",
        unprepared.as_secs_f64() * 1000.0 / 30.0
    );
    println!(
        "Reuse interactive fields: {:.2} ms/query",
        prepared.as_secs_f64() * 1000.0 / 30.0
    );
    println!(
        "Query speedup: {:.2}x",
        unprepared.as_secs_f64() / prepared.as_secs_f64()
    );
}
