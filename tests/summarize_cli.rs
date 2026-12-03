use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::{Value, json};

struct Harness {
    root: tempfile::TempDir,
}

impl Harness {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("config")).unwrap();
        std::fs::create_dir(root.path().join("sessions")).unwrap();
        std::fs::write(
            root.path().join("config/config.toml"),
            "cache_enabled = true\n",
        )
        .unwrap();
        let harness = Self { root };
        for (id, project, began, used, messages) in [
            (
                "one",
                Some("/projects/alpha"),
                Some("2026-06-01T10:00:00Z"),
                Some("2026-06-08T16:30:00Z"),
                7,
            ),
            (
                "two",
                Some("/projects/beta"),
                Some("2026-06-02T10:00:00Z"),
                Some("2026-06-09T16:30:00Z"),
                11,
            ),
            ("undated", None, None, None, 0),
        ] {
            harness.session(id, project, began, used, messages);
        }
        harness
    }

    fn session(
        &self,
        id: &str,
        project: Option<&str>,
        began: Option<&str>,
        used: Option<&str>,
        messages: usize,
    ) {
        let value = json!({ "id": id, "name": format!("Session {id}"), "project_path": project, "date_began": began, "date_last_used": used, "message_count": messages, "messages": [] });
        std::fs::write(
            self.root.path().join("sessions").join(format!("{id}.json")),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_auryn"));
        command
            .args(args)
            .env("AURYN_CONFIG_DIR", self.root.path().join("config"))
            .env("AURYN_CACHE_DIR", self.root.path().join("cache"))
            .env("AURYN_FAKE", "1")
            .env("AURYN_FAKE_DIR", self.root.path().join("sessions"));
        for provider in ["CLAUDE", "CODEX", "GEMINI", "COPILOT"] {
            command.env(
                format!("AURYN_{provider}_DIR"),
                self.root.path().join(format!("no-{provider}")),
            );
        }
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn database(&self) -> PathBuf {
        self.root.path().join("cache/sessions.sqlite3")
    }
}

#[test]
fn all_groupings_reconcile_with_the_listing_and_emit_only_aggregates() {
    let harness = Harness::new();
    let listing = harness.json(&["list", "--json"]);
    for group in [
        "day", "week", "month", "project", "repo", "provider", "none",
    ] {
        let report = harness.json(&[
            "summarize",
            "--last",
            "all",
            "--group-by",
            group,
            "--format",
            "json",
        ]);
        assert_eq!(
            report["totals"]["session_count"],
            listing.as_array().unwrap().len()
        );
        assert_eq!(report["totals"]["message_count"], 18);
        let sum: u64 = report["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["session_count"].as_u64().unwrap())
            .sum();
        assert_eq!(sum, 3);
        assert!(report.get("preview_messages").is_none());
        assert!(report["buckets"][0].get("sessions").is_none());
        assert_eq!(report["group_by"], group);
    }
}

#[test]
fn date_project_and_provider_filters_compose_across_list_search_and_summary() {
    let harness = Harness::new();
    let selection = [
        "--since",
        "2026-06-08T00:00:00Z",
        "--until",
        "2026-06-09T00:00:00Z",
        "--provider",
        "fake",
        "--project",
        "/projects/alpha",
    ];
    let mut list = vec!["list", "--json"];
    list.extend(selection);
    let listing = harness.json(&list);
    assert_eq!(listing.as_array().unwrap().len(), 1);
    for command in ["filter", "search"] {
        let mut args = vec![command, "Session", "--json"];
        args.extend(selection);
        assert_eq!(harness.json(&args), listing);
    }
    let mut args = vec!["summarize", "--format", "json"];
    args.extend(selection);
    let report = harness.json(&args);
    assert_eq!(report["totals"]["session_count"], 1);
    assert_eq!(report["totals"]["message_count"], 7);
    let began = harness.json(&[
        "summarize",
        "--by",
        "began",
        "--since",
        "2026-06-01T00:00:00Z",
        "--until",
        "2026-06-02T00:00:00Z",
        "--format",
        "json",
    ]);
    assert_eq!(began["totals"]["session_count"], 1);
}

#[test]
fn cached_reports_need_no_conversation_files_and_normal_reports_refresh_changes() {
    let harness = Harness::new();
    let first = harness.json(&["summarize", "--last", "all", "--format", "json"]);
    harness.session(
        "three",
        Some("/projects/alpha"),
        None,
        Some("2026-06-10T12:00:00Z"),
        5,
    );
    let cached = harness.json(&["summarize", "--last", "all", "--cached", "--format", "json"]);
    assert_eq!(cached["totals"], first["totals"]);
    assert_eq!(cached["indexed_at"], first["indexed_at"]);
    assert_eq!(cached["cached"], true);
    let refreshed = harness.json(&["summarize", "--last", "all", "--format", "json"]);
    assert_eq!(refreshed["totals"]["session_count"], 4);
    assert_eq!(refreshed["totals"]["message_count"], 23);
    std::fs::remove_dir_all(harness.root.path().join("sessions")).unwrap();
    let cached = harness.json(&["summarize", "--last", "all", "--cached", "--format", "json"]);
    assert_eq!(cached["totals"], refreshed["totals"]);
}

#[test]
fn cached_mode_requires_a_completed_snapshot_without_creating_a_database() {
    let harness = Harness::new();
    let output = harness.run(&["summarize", "--cached"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("without --cached"));
    assert!(!harness.database().exists());
}

#[test]
fn disabled_cache_and_failed_storage_still_produce_fresh_reports() {
    let harness = Harness::new();
    std::fs::write(
        harness.root.path().join("config/config.toml"),
        "cache_enabled = false\n",
    )
    .unwrap();
    let report = harness.json(&["summarize", "--last", "all", "--format", "json"]);
    assert_eq!(report["totals"]["session_count"], 3);
    assert!(!harness.database().exists());
    assert!(!harness.run(&["summarize", "--cached"]).status.success());
    std::fs::write(
        harness.root.path().join("config/config.toml"),
        "cache_enabled = true\n",
    )
    .unwrap();
    std::fs::write(harness.root.path().join("cache"), "not a directory").unwrap();
    let report = harness.json(&["summarize", "--last", "all", "--format", "json"]);
    assert_eq!(report["totals"]["session_count"], 3);
    assert!(!report["warnings"].as_array().unwrap().is_empty());
    assert_eq!(
        std::fs::read_to_string(harness.root.path().join("cache")).unwrap(),
        "not a directory"
    );
}

#[test]
fn text_markdown_and_json_can_be_written_to_files() {
    let harness = Harness::new();
    for (format, expected) in [
        ("text", "Work summary"),
        ("md", "# Work summary"),
        ("json", "\"totals\""),
    ] {
        let path = harness.root.path().join(format!("report.{format}"));
        let output = harness.run(&[
            "summarize",
            "--last",
            "all",
            "--group-by",
            "provider",
            "--format",
            format,
            "--out",
            path.to_str().unwrap(),
        ]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty());
        let rendered = std::fs::read_to_string(path).unwrap();
        assert!(rendered.contains(expected));
        if format != "json" {
            assert!(rendered.contains("days represented"));
            assert!(rendered.contains("not time worked"));
        }
    }
    let missing = harness.root.path().join("missing/report.json");
    assert!(
        !harness
            .run(&["summarize", "--out", missing.to_str().unwrap()])
            .status
            .success()
    );
}

#[test]
fn invalid_arguments_fail_before_any_index_is_created() {
    let harness = Harness::new();
    for args in [
        vec!["summarize", "--since", "yesterday"],
        vec!["summarize", "--last", "0d"],
        vec!["summarize", "--last", "7d", "--until", "2026-06-01"],
        vec!["summarize", "--group-by", "nonsense"],
        vec!["list", "--since", "2026-06-20", "--until", "2026-06-01"],
        vec!["filter", "Session", "--provider", "nonsense"],
    ] {
        let output = harness.run(&args);
        assert!(!output.status.success(), "{args:?}");
        assert!(output.stdout.is_empty());
        assert!(!harness.database().exists());
    }
}

#[test]
fn default_summary_range_includes_today_and_excludes_undated_sessions() {
    let harness = Harness::new();
    let now = chrono::Utc::now();
    harness.session(
        "today",
        Some("/projects/today"),
        None,
        Some(&now.to_rfc3339()),
        9,
    );
    let report = harness.json(&["summarize", "--format", "json"]);
    assert_eq!(report["group_by"], "day");
    let since =
        chrono::DateTime::parse_from_rfc3339(report["range"]["since"].as_str().unwrap()).unwrap();
    let until =
        chrono::DateTime::parse_from_rfc3339(report["range"]["until_exclusive"].as_str().unwrap())
            .unwrap();
    assert!(since <= now && now < until);
    assert!(
        report["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .all(|b| b["key"].is_string())
    );
    assert!(report["totals"]["message_count"].as_u64().unwrap() >= 9);
}

#[test]
fn closing_the_output_pipe_is_a_successful_exit_for_text_and_json() {
    use std::process::Stdio;
    let harness = Harness::new();
    for format in ["text", "json"] {
        let mut command = harness.command(&["summarize", "--last", "all", "--format", format]);
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(child.stdout.take());
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
