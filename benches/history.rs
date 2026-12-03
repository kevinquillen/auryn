mod support;

use std::hint::black_box;
use std::process::Command;
use std::time::{Duration, Instant};

use auryn::tui::state::TuiState;
use serde::Serialize;

const BATCH_SIZE: usize = 256;

#[derive(Serialize)]
struct Memory {
    resident_mib: f64,
    peak_resident_mib: f64,
}

#[derive(Serialize)]
struct Measurement<'a> {
    scenario: &'a str,
    sessions: usize,
    preview_mib: f64,
    load_ms: f64,
    prepare_snapshot_ms: Option<f64>,
    max_loading_batch_ms: Option<f64>,
    query_ms: f64,
    max_filtered_update_ms: f64,
    memory_before_load: Option<Memory>,
    memory_after_load: Option<Memory>,
    memory_after_updates: Option<Memory>,
}

/// Reads Linux resident and peak resident memory without retaining a second corpus.
fn memory() -> Option<Memory> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let value = |label| {
        status
            .lines()
            .find_map(|line| {
                line.strip_prefix(label)?
                    .split_whitespace()
                    .next()?
                    .parse::<f64>()
                    .ok()
            })
            .map(|kib| kib / 1024.0)
    };
    Some(Memory {
        resident_mib: value("VmRSS:")?,
        peak_resident_mib: value("VmHWM:")?,
    })
}

/// Exercises snapshot loading or filtered batch loading in an isolated process.
fn measure(scenario: &str, count: usize) {
    let memory_before_load = memory();
    let started = Instant::now();
    let mut prepare_snapshot_ms = None;
    let mut max_loading_batch_ms = None;
    let mut state = if scenario == "snapshot" {
        let sessions = support::sessions(count);
        let prepare = Instant::now();
        let mut state = TuiState::new(sessions);
        state.set_text_filter("STAGING");
        prepare_snapshot_ms = Some(prepare.elapsed().as_secs_f64() * 1000.0);
        state
    } else {
        let mut state = TuiState::new(Vec::new());
        state.set_text_filter("STAGING");
        let mut maximum = Duration::ZERO;
        for start in (0..count).step_by(BATCH_SIZE) {
            let end = (start + BATCH_SIZE).min(count);
            let batch = (start..end).map(support::session).collect();
            let update = Instant::now();
            state.merge_sessions(batch);
            maximum = maximum.max(update.elapsed());
            assert_eq!(state.visible_count(), end);
        }
        max_loading_batch_ms = Some(maximum.as_secs_f64() * 1000.0);
        state
    };
    let load_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(state.visible_count(), count);
    let memory_after_load = memory();
    let started = Instant::now();
    for _ in 0..3 {
        for query in ["drpl", "STAGING", "postgres CI", "missingterm"] {
            state.set_text_filter(black_box(query));
            black_box(state.visible_count());
        }
    }
    let query_ms = started.elapsed().as_secs_f64() * 1000.0 / 12.0;
    state.set_text_filter("STAGING");
    let updated_count = count.min(1024);
    let mut maximum = Duration::ZERO;
    for start in (0..updated_count).step_by(BATCH_SIZE) {
        let end = (start + BATCH_SIZE).min(updated_count);
        let batch = (start..end)
            .map(|index| {
                let mut session = support::session(index);
                for message in &mut session.preview_messages {
                    message.content = "production only".to_string();
                }
                session
            })
            .collect();
        let update = Instant::now();
        state.merge_sessions(batch);
        maximum = maximum.max(update.elapsed());
        assert_eq!(state.visible_count(), count - end);
    }
    let update = Instant::now();
    state.merge_sessions((count..count + BATCH_SIZE).map(support::session).collect());
    maximum = maximum.max(update.elapsed());
    assert_eq!(state.visible_count(), count - updated_count + BATCH_SIZE);
    assert_eq!(state.total_count(), count + BATCH_SIZE);
    let preview_bytes: usize = support::session(0)
        .preview_messages
        .iter()
        .map(|message| message.content.len())
        .sum();
    println!(
        "{}",
        serde_json::to_string(&Measurement {
            scenario,
            sessions: count,
            preview_mib: (preview_bytes * count) as f64 / 1_048_576.0,
            load_ms,
            prepare_snapshot_ms,
            max_loading_batch_ms,
            query_ms,
            max_filtered_update_ms: maximum.as_secs_f64() * 1000.0,
            memory_before_load,
            memory_after_load,
            memory_after_updates: memory(),
        })
        .unwrap()
    );
}

fn main() {
    if cfg!(debug_assertions) {
        println!("Run cargo bench --bench history to measure large-history memory and search.");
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
    if arguments
        .get(1)
        .is_some_and(|argument| argument == "--scenario")
    {
        let scenario = arguments.get(2).expect("missing benchmark scenario");
        assert!(matches!(scenario.as_str(), "snapshot" | "batches"));
        measure(scenario, count);
        return;
    }
    for scenario in ["snapshot", "batches"] {
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--scenario", scenario])
            .status()
            .unwrap();
        assert!(status.success(), "{scenario} benchmark failed");
    }
}
