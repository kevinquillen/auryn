#[allow(dead_code, reason = "Other benchmarks also use the collecting helper.")]
mod support;

use std::path::Path;
use std::process::Command;
use std::time::Instant;

use auryn::cache::SessionCache;
use rusqlite::{Connection, params};
use serde_json::json;

/// Seeds outside measured processes so fixture construction does not inflate their peaks.
fn seed(path: &Path, count: usize) {
    drop(SessionCache::open(path, "benchmark".to_string()).unwrap());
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
            let session = support::session(index);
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

/// Compares the former full snapshot with streaming replay of the same SQLite rows.
fn measure(path: &Path, scenario: &str, count: usize) {
    let cache = SessionCache::open(path, "benchmark".to_string()).unwrap();
    let start = Instant::now();
    let mut visited = 0;
    let mut preview_bytes = 0;
    let mut visit = |session: &auryn::models::Session| {
        visited += 1;
        preview_bytes += session
            .preview_messages
            .iter()
            .map(|m| m.content.len())
            .sum::<usize>();
    };
    if scenario == "collect" {
        let sessions = cache.load().unwrap();
        for session in &sessions {
            visit(session);
        }
        std::hint::black_box(&sessions);
    } else {
        cache.visit_cached(&mut |session| visit(&session)).unwrap();
    }
    assert_eq!(visited, count);
    let expected_bytes: usize = support::session(0)
        .preview_messages
        .iter()
        .map(|m| m.content.len())
        .sum();
    assert_eq!(preview_bytes, expected_bytes * count);
    println!(
        "{}",
        json!({
            "scenario": scenario, "sessions": count,
            "preview_mib": preview_bytes as f64 / 1_048_576.0,
            "replay_ms": start.elapsed().as_secs_f64() * 1000.0,
            "peak_resident_mib": peak_resident_mib(),
        })
    );
}

fn main() {
    if cfg!(debug_assertions) {
        println!("Run cargo bench --bench cache to compare collected and streaming cache replay.");
        return;
    }
    let count = std::env::var("AURYN_BENCH_SESSIONS")
        .ok()
        .map(|value| {
            value
                .parse::<usize>()
                .expect("AURYN_BENCH_SESSIONS must be a positive integer")
        })
        .unwrap_or(50_000);
    assert!(count > 0);
    let arguments: Vec<_> = std::env::args().collect();
    if arguments.get(1).is_some_and(|arg| arg == "--scenario") {
        let scenario = &arguments[2];
        assert!(matches!(scenario.as_str(), "collect" | "stream"));
        measure(Path::new(&arguments[3]), scenario, count);
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache/sessions.sqlite3");
    seed(&path, count);
    for scenario in ["collect", "stream"] {
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--scenario", scenario])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success(), "{scenario} benchmark failed");
    }
}
