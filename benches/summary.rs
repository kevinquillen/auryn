#[allow(dead_code, reason = "Other benchmarks use the collecting helpers.")]
mod support;

use std::path::Path;
use std::process::Command;
use std::time::Instant;

use auryn::metadata::MetadataStore;
use auryn::search::Filter;
use auryn::summary::{Format, GroupBy, Report};
use chrono::DateTime;
use rusqlite::{Connection, params};
use serde_json::json;

/// Seeds the corpus outside measured processes, including previews that reports must not load.
fn seed(path: &Path, count: usize) {
    let mut store = MetadataStore::open(path, "benchmark".to_string()).unwrap();
    let mut refresh = store.begin_refresh().unwrap();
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
            let mut session = support::session(index);
            if index.is_multiple_of(3) {
                session.project_path = Some(format!("/work/projects/unique-{index}").into());
            }
            session.date_began = DateTime::from_timestamp(
                1_767_225_600 + (index % 90) as i64 * 86_400 + (index % 86_400) as i64,
                0,
            );
            session.date_last_used = session.date_began;
            refresh.push(&session).unwrap();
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
    assert_eq!(refresh.publish().unwrap().session_count, count);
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

fn measure(path: &Path, count: usize, group: GroupBy) {
    let store = MetadataStore::open(path, "benchmark".to_string()).unwrap();
    let started = Instant::now();
    let report = Report::build(&store, &Filter::none(), group).unwrap();
    let aggregate_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(report.totals.counts.session_count, count as u64);
    assert_eq!(report.totals.counts.message_count, count as u64 * 100);
    assert_eq!(
        report
            .buckets
            .iter()
            .map(|bucket| bucket.counts.session_count)
            .sum::<u64>(),
        count as u64
    );
    let started = Instant::now();
    report.write_to(&mut std::io::sink(), Format::Json).unwrap();
    let output_ms = started.elapsed().as_secs_f64() * 1000.0;
    let preview_bytes: usize = support::session(0)
        .preview_messages
        .iter()
        .map(|m| m.content.len())
        .sum();
    println!(
        "{}",
        json!({
            "sessions": count, "group_by": group.as_str(), "buckets": report.buckets.len(),
            "stored_preview_mib": preview_bytes as f64 * count as f64 / 1_048_576.0,
            "aggregate_ms": aggregate_ms, "json_output_ms": output_ms, "peak_resident_mib": peak_resident_mib(),
        })
    );
}

fn main() {
    if cfg!(debug_assertions) {
        println!(
            "Run cargo bench --bench summary to measure aggregate reports without loading previews."
        );
        return;
    }
    let arguments: Vec<_> = std::env::args().collect();
    if arguments.get(1).is_some_and(|arg| arg == "--group") {
        measure(
            Path::new(&arguments[3]),
            arguments[4].parse().unwrap(),
            arguments[2].parse().unwrap(),
        );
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
        for group in ["day", "provider", "project", "repo"] {
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--group", group])
                .arg(&path)
                .arg(count.to_string())
                .status()
                .unwrap();
            assert!(status.success(), "{group} benchmark failed");
        }
    }
}
