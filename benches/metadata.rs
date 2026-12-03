#[allow(dead_code, reason = "Other benchmarks also use the collecting helper.")]
mod support;

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use auryn::metadata::MetadataStore;
use auryn::models::{ProviderKind, Session};
use auryn::search::Filter;
use chrono::DateTime;
use rusqlite::{Connection, params};
use serde_json::json;

fn session(index: usize) -> Session {
    let mut session = support::session(index);
    if index.is_multiple_of(3) {
        session.project_path = Some(PathBuf::from(format!("/work/projects/unique-{index}")));
    }
    session.date_began = DateTime::from_timestamp(10_000 + index as i64, 0);
    session.date_last_used = DateTime::from_timestamp(20_000 + index as i64, 0);
    session
}

/// Seeds preview payloads outside measured processes, alongside their metadata snapshot.
fn seed(path: &Path, count: usize) {
    drop(MetadataStore::open(path, "benchmark".to_string()).unwrap());
    let mut connection = Connection::open(path).unwrap();
    let transaction = connection.transaction().unwrap();
    {
        let mut insert = transaction
            .prepare(
                "INSERT INTO session_cache_v1 (scope, key, source, fingerprint, session, name)
             VALUES ('benchmark', ?1, 'source', 'fingerprint', ?2, ?3)",
            )
            .unwrap();
        for index in 0..count {
            let session = session(index);
            insert
                .execute(params![
                    session.id,
                    serde_json::to_string(&session).unwrap(),
                    session.session_name
                ])
                .unwrap();
        }
    }
    transaction.commit().unwrap();
}

fn peak_resident_mib() -> Option<f64> {
    std::fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|line| {
            line.strip_prefix("VmHWM:")?
                .split_whitespace()
                .next()?
                .parse::<f64>()
                .ok()
                .map(|kib| kib / 1024.0)
        })
}

fn measure(path: &Path, scenario: &str, count: usize) {
    let mut store = MetadataStore::open(path, "benchmark".to_string()).unwrap();
    if scenario.ends_with("refresh") {
        let started = Instant::now();
        let mut refresh = store.begin_refresh().unwrap();
        for index in 0..count {
            refresh.push(&session(index)).unwrap();
        }
        let staged_ms = started.elapsed().as_secs_f64() * 1000.0;
        let published = Instant::now();
        assert_eq!(refresh.publish().unwrap().session_count, count);
        println!(
            "{}",
            json!({
                "scenario": scenario, "sessions": count, "stage_ms": staged_ms,
                "publish_ms": published.elapsed().as_secs_f64() * 1000.0,
                "peak_resident_mib": peak_resident_mib(),
            })
        );
        return;
    }
    let started = Instant::now();
    let mut visited = 0;
    let mut messages = 0;
    store
        .visit(&Filter::none(), &mut |metadata| {
            visited += 1;
            messages += metadata.message_count;
            ControlFlow::Continue(())
        })
        .unwrap();
    assert_eq!(visited, count);
    assert_eq!(messages, count * 100);
    let stream_ms = started.elapsed().as_secs_f64() * 1000.0;
    let selective = Filter {
        since: DateTime::from_timestamp(20_000 + (count - count / 100) as i64, 0),
        ..Filter::none()
    };
    let grouped = Filter {
        provider: Some(ProviderKind::Claude),
        project: Some(PathBuf::from("/work/projects/project-7")),
        ..Filter::none()
    };
    let expected = (0..count).filter(|index| index % 30 == 7).count();
    let unique = Filter {
        project: Some(PathBuf::from(format!(
            "/work/projects/unique-{}",
            (count - 1) / 3 * 3
        ))),
        ..Filter::none()
    };
    let count_ms = |filter: &Filter, expected| {
        let started = Instant::now();
        for _ in 0..30 {
            assert_eq!(store.count(filter).unwrap(), expected);
        }
        started.elapsed().as_secs_f64() * 1000.0 / 30.0
    };
    let date_count_ms = count_ms(&selective, count / 100);
    let project_provider_count_ms = count_ms(&grouped, expected);
    let unique_project_count_ms = count_ms(&unique, 1);
    let started = Instant::now();
    let page = store.page(&Filter::none(), 25, 0).unwrap();
    assert_eq!(page.len(), count.min(25));
    assert_eq!(page[0].id, session(count - 1).id);
    let first_page_ms = started.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    let page = store
        .page(&Filter::none(), 25, count.saturating_sub(25))
        .unwrap();
    assert_eq!(page.len(), count.min(25));
    let deep_page_ms = started.elapsed().as_secs_f64() * 1000.0;
    let preview_bytes: usize = support::session(0)
        .preview_messages
        .iter()
        .map(|m| m.content.len())
        .sum();
    println!(
        "{}",
        json!({
            "scenario": scenario, "sessions": count,
            "stored_preview_mib": preview_bytes as f64 * count as f64 / 1_048_576.0,
            "stream_ms": stream_ms, "date_count_ms": date_count_ms,
            "project_provider_count_ms": project_provider_count_ms, "unique_project_count_ms": unique_project_count_ms,
            "first_page_ms": first_page_ms, "deep_page_ms": deep_page_ms,
            "peak_resident_mib": peak_resident_mib(),
        })
    );
}

fn main() {
    if cfg!(debug_assertions) {
        println!("Run cargo bench --bench metadata to measure metadata indexing and queries.");
        return;
    }
    let arguments: Vec<_> = std::env::args().collect();
    if arguments.get(1).is_some_and(|arg| arg == "--scenario") {
        let count = arguments[4].parse().unwrap();
        let scenario = &arguments[2];
        assert!(matches!(
            scenario.as_str(),
            "cold_refresh" | "warm_refresh" | "query"
        ));
        measure(Path::new(&arguments[3]), scenario, count);
        return;
    }
    let counts = std::env::var("AURYN_BENCH_SESSIONS")
        .ok()
        .map(|value| {
            vec![
                value
                    .parse::<usize>()
                    .expect("AURYN_BENCH_SESSIONS must be a positive integer"),
            ]
        })
        .unwrap_or_else(|| vec![10_000, 50_000, 100_000]);
    for count in counts {
        assert!(count > 0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache/sessions.sqlite3");
        seed(&path, count);
        for scenario in ["cold_refresh", "warm_refresh", "query"] {
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--scenario", scenario])
                .arg(&path)
                .arg(count.to_string())
                .status()
                .unwrap();
            assert!(status.success(), "{scenario} benchmark failed");
        }
    }
}
