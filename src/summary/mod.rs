//! Offline work reports over canonical metadata, with aggregation performed by SQLite.

pub mod period;
mod render;
pub use render::Format;
mod repo;
pub mod source;

use std::cmp::Ordering;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

use anyhow::Context;
use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Utc};
use rusqlite::{
    OptionalExtension, Row,
    functions::{Context as SqlContext, FunctionFlags},
    params_from_iter,
};
use serde::Serialize;

use crate::metadata::MetadataStore;
use crate::models::{DateField, ProviderKind};
use crate::search::Filter;
use period::Range;

/// The dimension used to attribute each selected session to one report bucket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupBy {
    #[default]
    Day,
    Week,
    Month,
    Project,
    Repo,
    Provider,
    None,
}

impl GroupBy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Project => "project",
            Self::Repo => "repo",
            Self::Provider => "provider",
            Self::None => "none",
        }
    }

    fn calendar(self) -> bool {
        matches!(self, Self::Day | Self::Week | Self::Month)
    }
}

impl FromStr for GroupBy {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "day" => Ok(Self::Day),
            "week" => Ok(Self::Week),
            "month" => Ok(Self::Month),
            "project" => Ok(Self::Project),
            "repo" => Ok(Self::Repo),
            "provider" => Ok(Self::Provider),
            "none" => Ok(Self::None),
            _ => Err("expected day, week, month, project, repo, provider, or none".to_string()),
        }
    }
}

/// Whole-session metrics; attributed days count selected dates, not every day of activity.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub session_count: u64,
    pub message_count: u64,
    pub project_count: u64,
    pub provider_count: u64,
    pub attributed_days: u64,
}

/// A single aggregate group without session bodies or per-session references.
#[derive(Debug, Clone, Serialize)]
pub struct Bucket {
    pub key: Option<String>,
    pub label: String,
    #[serde(flatten)]
    pub counts: Counts,
    #[serde(skip)]
    date: Option<NaiveDate>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Totals {
    #[serde(flatten)]
    pub counts: Counts,
    pub first_activity: Option<DateTime<Utc>>,
    pub last_activity: Option<DateTime<Utc>>,
    pub session_span_seconds: Option<i64>,
}

/// A consistent report over one completed metadata snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub range: Range,
    pub group_by: GroupBy,
    pub by: DateField,
    pub timezone: String,
    pub indexed_at: DateTime<Utc>,
    pub cached: bool,
    pub totals: Totals,
    pub buckets: Vec<Bucket>,
    pub warnings: Vec<String>,
}

impl Report {
    pub fn build(store: &MetadataStore, filter: &Filter, group: GroupBy) -> anyhow::Result<Self> {
        build_in_zone(store, filter, group, Local, "system-local")
    }

    /// Uses caller-selected IDs for text matches while retaining structured filter semantics.
    pub(crate) fn build_selected(
        store: &MetadataStore,
        filter: &Filter,
        group: GroupBy,
        selection: Selection<'_>,
    ) -> anyhow::Result<Self> {
        build_with_selection(store, filter, group, Local, "system-local", Some(selection))
    }
}

pub(crate) struct Selection<'a> {
    pub ids: &'a [String],
    pub revision: i64,
    pub cancelled: &'a AtomicBool,
}

pub(crate) fn plain_label(value: &str) -> String {
    render::clean(value, false)
}

fn build_in_zone<Tz: TimeZone + Clone + Send + 'static>(
    store: &MetadataStore,
    filter: &Filter,
    group: GroupBy,
    zone: Tz,
    zone_label: &str,
) -> anyhow::Result<Report> {
    build_with_selection(store, filter, group, zone, zone_label, None)
}

fn build_with_selection<Tz: TimeZone + Clone + Send + 'static>(
    store: &MetadataStore,
    filter: &Filter,
    group: GroupBy,
    zone: Tz,
    zone_label: &str,
    selection: Option<Selection<'_>>,
) -> anyhow::Result<Report> {
    let flags = FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_DIRECTONLY;
    let day_zone = zone.clone();
    store
        .connection()
        .create_scalar_function("auryn_day", 2, flags, move |ctx| {
            Ok(sql_date(ctx)?.map(|date| date.with_timezone(&day_zone).date_naive().to_string()))
        })?;
    if group.calendar() {
        store
            .connection()
            .create_scalar_function("auryn_bucket", 2, flags, move |ctx| {
                sql_date(ctx)?
                    .map(|date| {
                        period::bucket(date.with_timezone(&zone).date_naive(), group)
                            .map(|date| date.to_string())
                            .map_err(|error| rusqlite::Error::UserFunctionError(error.into()))
                    })
                    .transpose()
            })?;
    }
    store.read_snapshot(|store, snapshot| {
        let snapshot = snapshot.context("no completed metadata snapshot is available")?;
        let mut structured = filter.clone();
        if let Some(selection) = &selection {
            anyhow::ensure!(snapshot.revision == selection.revision, "the completed index changed since these results were loaded");
            prepare_selection(store, selection)?;
            structured.text = None;
        }
        let (mut clause, values) = store.where_clause(&structured)?;
        if selection.is_some() { clause.push_str(" AND id IN (SELECT id FROM temp.summary_selected)"); }
        if group == GroupBy::Repo { prepare_repos(store, &clause, &values)?; }
        let (seconds, nanos) = date_columns(filter.date_field);
        let counts = format!("COUNT(*), COALESCE(SUM(message_count), 0), COUNT(DISTINCT project_key), COUNT(DISTINCT provider), COUNT(DISTINCT auryn_day({seconds}, {nanos}))");
        let totals = store.connection().query_row(&format!("SELECT {counts} FROM session_metadata{clause}"), params_from_iter(values.iter()), |row| read_counts(row, 0))?;
        let first_activity = activity_bound(store, &clause, &values, DateField::Began, "ASC")?;
        let last_activity = activity_bound(store, &clause, &values, DateField::LastUsed, "DESC")?;
        let session_span_seconds = first_activity.zip(last_activity).map(|(first, last)| (last - first).num_seconds()).filter(|seconds| *seconds >= 0);
        let (key, from) = match group {
            GroupBy::Day | GroupBy::Week | GroupBy::Month => (format!("auryn_bucket({seconds}, {nanos})"), "session_metadata"),
            GroupBy::Project => ("project_key".to_string(), "session_metadata"),
            GroupBy::Repo => ("COALESCE(r.root, m.project_key)".to_string(), "session_metadata m LEFT JOIN temp.summary_repos r ON m.project_key = r.project"),
            GroupBy::Provider => ("provider".to_string(), "session_metadata"),
            GroupBy::None => ("'all'".to_string(), "session_metadata"),
        };
        let mut statement = store.connection().prepare(&format!("SELECT {key} AS bucket_key, {counts} FROM {from}{clause} GROUP BY bucket_key"))?;
        let rows = statement.query_map(params_from_iter(values.iter()), |row| Ok((row.get::<_, Option<String>>(0)?, read_counts(row, 1)?)))?;
        let mut buckets = Vec::new();
        for row in rows {
            let (key, counts) = row?;
            let date = if group.calendar() { key.as_deref().map(|key| key.parse::<NaiveDate>()).transpose()? } else { None };
            let label = match (&key, group) {
                (None, GroupBy::Day | GroupBy::Week | GroupBy::Month) => "(undated)".to_string(),
                (None, _) => "(no project)".to_string(),
                (Some(_), GroupBy::None) => "All sessions".to_string(),
                (Some(key), GroupBy::Provider) => key.parse::<ProviderKind>().map_err(anyhow::Error::msg)?.display_name().to_string(),
                (Some(_), GroupBy::Week) => { let date = date.context("missing week date")?; format!("{}-W{:02} (week of {date})", date.iso_week().year(), date.iso_week().week()) },
                (Some(_), GroupBy::Month) => date.context("missing month date")?.format("%Y-%m").to_string(),
                (Some(key), _) => key.clone(),
            };
            buckets.push(Bucket { key, label, counts, date });
        }
        buckets.sort_by(|a, b| if group.calendar() {
            match (a.date, b.date) { (Some(a), Some(b)) => a.cmp(&b), (None, Some(_)) => Ordering::Greater, (Some(_), None) => Ordering::Less, _ => Ordering::Equal }
        } else { b.counts.session_count.cmp(&a.counts.session_count).then_with(|| a.key.is_none().cmp(&b.key.is_none())).then_with(|| a.key.cmp(&b.key)) });
        Ok(Report {
            range: Range { since: filter.since, until_exclusive: filter.until }, group_by: group, by: filter.date_field,
            timezone: zone_label.to_string(), indexed_at: snapshot.completed_at, cached: false,
            totals: Totals { counts: totals, first_activity, last_activity, session_span_seconds }, buckets, warnings: Vec::new(),
        })
    })
}

fn prepare_selection(store: &MetadataStore, selection: &Selection<'_>) -> anyhow::Result<()> {
    store.connection().execute_batch(
        "DROP TABLE IF EXISTS temp.summary_selected;
         CREATE TEMP TABLE summary_selected (id TEXT PRIMARY KEY NOT NULL) WITHOUT ROWID;",
    )?;
    let mut insert = store
        .connection()
        .prepare("INSERT OR IGNORE INTO temp.summary_selected VALUES (?1)")?;
    for batch in selection.ids.chunks(128) {
        anyhow::ensure!(
            !selection.cancelled.load(AtomicOrdering::Relaxed),
            "summary cancelled"
        );
        for id in batch {
            insert.execute([id])?;
        }
    }
    Ok(())
}

fn date_columns(field: DateField) -> (&'static str, &'static str) {
    match field {
        DateField::Began => (
            "COALESCE(began_seconds, used_seconds)",
            "COALESCE(began_nanos, used_nanos)",
        ),
        DateField::LastUsed => (
            "COALESCE(used_seconds, began_seconds)",
            "COALESCE(used_nanos, began_nanos)",
        ),
    }
}

fn activity_bound(
    store: &MetadataStore,
    clause: &str,
    values: &[rusqlite::types::Value],
    field: DateField,
    order: &str,
) -> anyhow::Result<Option<DateTime<Utc>>> {
    let (seconds, nanos) = date_columns(field);
    let date = store.connection().query_row(
        &format!("SELECT {seconds}, {nanos} FROM session_metadata{clause} AND {seconds} IS NOT NULL ORDER BY {seconds} {order}, {nanos} {order} LIMIT 1"),
        params_from_iter(values.iter()), |row| Ok((row.get::<_, i64>(0)?, row.get::<_, u32>(1)?)),
    ).optional()?;
    date.map(|(s, n)| DateTime::from_timestamp(s, n).context("invalid activity timestamp"))
        .transpose()
}

fn sql_date(ctx: &SqlContext<'_>) -> rusqlite::Result<Option<DateTime<Utc>>> {
    ctx.get::<Option<i64>>(0)?
        .map(|seconds| {
            DateTime::from_timestamp(seconds, ctx.get(1)?).ok_or(rusqlite::Error::InvalidQuery)
        })
        .transpose()
}

fn read_counts(row: &Row<'_>, start: usize) -> rusqlite::Result<Counts> {
    Ok(Counts {
        session_count: read_count(row, start)?,
        message_count: read_count(row, start + 1)?,
        project_count: read_count(row, start + 2)?,
        provider_count: read_count(row, start + 3)?,
        attributed_days: read_count(row, start + 4)?,
    })
}

fn prepare_repos(
    store: &MetadataStore,
    clause: &str,
    values: &[rusqlite::types::Value],
) -> anyhow::Result<()> {
    store.connection().execute_batch("DROP TABLE IF EXISTS temp.summary_repos; CREATE TEMP TABLE summary_repos (project TEXT PRIMARY KEY NOT NULL, root TEXT) WITHOUT ROWID;")?;
    let mut statement = store.connection().prepare(&format!("SELECT project_key, MIN(project_path) FROM session_metadata{clause} AND project_key IS NOT NULL GROUP BY project_key"))?;
    let mut insert = store
        .connection()
        .prepare("INSERT INTO temp.summary_repos VALUES (?1, ?2)")?;
    let rows = statement.query_map(params_from_iter(values.iter()), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut resolver = repo::Resolver::default();
    for row in rows {
        let (key, project) = row?;
        let root = resolver.resolve(std::path::Path::new(&project));
        insert.execute(rusqlite::params![
            key,
            root.as_deref().and_then(std::path::Path::to_str)
        ])?;
    }
    Ok(())
}

fn read_count(row: &Row<'_>, column: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(column)?;
    value
        .try_into()
        .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Session, SessionMetadata};
    use std::collections::{HashMap, HashSet};
    use std::path::PathBuf;

    fn session(index: i64) -> Session {
        Session {
            id: format!("session-{index}"),
            provider: if index % 2 == 0 {
                ProviderKind::Claude
            } else {
                ProviderKind::Codex
            },
            provider_session_id: index.to_string(),
            session_name: format!("Session {index}"),
            project_path: (index % 3 != 0)
                .then(|| PathBuf::from(format!("/project-{}", index % 2))),
            date_began: (index % 11 != 0)
                .then(|| DateTime::from_timestamp(1_772_323_200 + index, 0).unwrap()),
            date_last_used: (index % 7 != 0).then(|| {
                DateTime::from_timestamp(1_772_928_000 + index * 50_400, index as u32).unwrap()
            }),
            message_count: (index + 1) as usize,
            preview_messages: Vec::new(),
            source_path: PathBuf::from(format!("/sessions/{index}")),
        }
    }

    fn store(sessions: &[Session]) -> MetadataStore {
        let mut store = MetadataStore::memory("summary-test".to_string()).unwrap();
        let mut refresh = store.begin_refresh().unwrap();
        for session in sessions {
            refresh.push(session).unwrap();
        }
        refresh.publish().unwrap();
        store
    }

    #[test]
    fn selected_ids_are_a_set_and_still_obey_structured_filters() {
        let rows: Vec<_> = (0..8).map(session).collect();
        let store = store(&rows);
        let revision = store.snapshot().unwrap().unwrap().revision;
        let cancelled = AtomicBool::new(false);
        let filter = Filter {
            text: Some("content selected by the UI".to_string()),
            provider: Some(ProviderKind::Claude),
            ..Filter::none()
        };
        for (ids, expected) in [
            (
                vec![
                    rows[0].id.clone(),
                    rows[0].id.clone(),
                    rows[1].id.clone(),
                    rows[2].id.clone(),
                ],
                2,
            ),
            (Vec::new(), 0),
        ] {
            let report = Report::build_selected(
                &store,
                &filter,
                GroupBy::None,
                Selection {
                    ids: &ids,
                    revision,
                    cancelled: &cancelled,
                },
            )
            .unwrap();
            assert_eq!(report.totals.counts.session_count, expected);
            assert_eq!(
                report.totals.counts.message_count,
                if expected == 0 { 0 } else { 4 }
            );
        }
    }

    #[test]
    fn sql_aggregates_reconcile_with_selected_metadata_for_every_basic_grouping() {
        let sessions: Vec<_> = (0..40).map(session).collect();
        let store = store(&sessions);
        let zone = chrono_tz::America::New_York;
        let mut filter = Filter::none();
        for field in [DateField::LastUsed, DateField::Began] {
            filter.date_field = field;
            for group in [
                GroupBy::Day,
                GroupBy::Week,
                GroupBy::Month,
                GroupBy::Project,
                GroupBy::Provider,
                GroupBy::None,
            ] {
                let report = build_in_zone(&store, &filter, group, zone, zone.name()).unwrap();
                let metadata: Vec<_> = sessions
                    .iter()
                    .map(SessionMetadata::from)
                    .filter(|s| filter.matches_metadata(s))
                    .collect();
                let mut expected: HashMap<Option<String>, (u64, u64)> = HashMap::new();
                let mut days = HashSet::new();
                for session in &metadata {
                    let date = field
                        .resolve(session.date_began, session.date_last_used)
                        .map(|date| date.with_timezone(&zone).date_naive());
                    days.extend(date);
                    let key = match group {
                        GroupBy::Day | GroupBy::Week | GroupBy::Month => {
                            date.map(|date| period::bucket(date, group).unwrap().to_string())
                        }
                        GroupBy::Provider => Some(session.provider.as_str().to_string()),
                        GroupBy::Project => session.project_path.as_ref().map(|path| {
                            path.components()
                                .collect::<PathBuf>()
                                .to_string_lossy()
                                .into_owned()
                        }),
                        GroupBy::None => Some("all".to_string()),
                        _ => unreachable!(),
                    };
                    let counts = expected.entry(key).or_default();
                    counts.0 += 1;
                    counts.1 += session.message_count as u64;
                }
                assert_eq!(report.totals.counts.session_count, metadata.len() as u64);
                assert_eq!(report.totals.counts.attributed_days, days.len() as u64);
                assert_eq!(report.totals.counts.project_count, 2);
                assert_eq!(report.totals.counts.provider_count, 2);
                let actual: HashMap<_, _> = report
                    .buckets
                    .iter()
                    .map(|b| {
                        (
                            b.key.clone(),
                            (b.counts.session_count, b.counts.message_count),
                        )
                    })
                    .collect();
                assert_eq!(actual, expected, "{group:?} {field:?}");
                assert_eq!(
                    report
                        .buckets
                        .iter()
                        .map(|b| b.counts.session_count)
                        .sum::<u64>(),
                    report.totals.counts.session_count
                );
                assert_eq!(
                    report
                        .buckets
                        .iter()
                        .map(|b| b.counts.message_count)
                        .sum::<u64>(),
                    report.totals.counts.message_count
                );
            }
        }
    }

    #[test]
    fn canonical_duplicates_and_gemini_forks_are_not_counted_as_separate_sessions() {
        let original = session(1);
        let mut duplicate = original.clone();
        duplicate.message_count = 99;
        duplicate.date_last_used = DateTime::from_timestamp(1_800_000_000, 0);
        let mut gemini = session(2);
        gemini.provider = ProviderKind::Gemini;
        let mut fork = gemini.clone();
        fork.id = "gemini:fork".to_string();
        fork.message_count = 42;
        fork.date_last_used = DateTime::from_timestamp(1_800_000_001, 0);
        let report = Report::build(
            &store(&[original, duplicate, gemini, fork]),
            &Filter::none(),
            GroupBy::None,
        )
        .unwrap();
        assert_eq!(report.totals.counts.session_count, 2);
        assert_eq!(report.totals.counts.message_count, 141);
    }

    #[test]
    fn project_groups_combine_component_equivalent_paths_on_every_platform() {
        let mut first = session(1);
        first.project_path = Some("/project/./widget/".into());
        let mut second = session(2);
        second.project_path = Some("/project/widget".into());
        let report =
            Report::build(&store(&[first, second]), &Filter::none(), GroupBy::Project).unwrap();
        assert_eq!(report.totals.counts.project_count, 1);
        assert_eq!(report.buckets.len(), 1);
        assert_eq!(report.buckets[0].counts.session_count, 2);
        let key = PathBuf::from(report.buckets[0].key.as_ref().unwrap());
        assert_eq!(key, PathBuf::from("/project/widget"));
    }

    #[test]
    fn calendar_days_are_local_dates_and_iso_weeks_cross_year_boundaries() {
        let mut session = session(1);
        session.date_began = None;
        session.date_last_used = Some(
            DateTime::parse_from_rfc3339("2027-01-01T02:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        );
        let store = store(&[session]);
        let day = build_in_zone(
            &store,
            &Filter::none(),
            GroupBy::Day,
            chrono_tz::America::New_York,
            "America/New_York",
        )
        .unwrap();
        assert_eq!(day.buckets[0].key.as_deref(), Some("2026-12-31"));
        let week = build_in_zone(&store, &Filter::none(), GroupBy::Week, Utc, "UTC").unwrap();
        assert_eq!(week.buckets[0].label, "2026-W53 (week of 2026-12-28)");
    }

    #[test]
    fn repo_grouping_combines_worktrees_and_preserves_unknown_projects() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        let worktree = dir.path().join("worktree");
        std::fs::create_dir_all(main.join(".git/worktrees/worktree")).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(
            worktree.join(".git"),
            "gitdir: ../main/.git/worktrees/worktree",
        )
        .unwrap();
        std::fs::write(main.join(".git/worktrees/worktree/commondir"), "../..").unwrap();
        let mut first = session(1);
        first.project_path = Some(main);
        let mut second = session(2);
        second.project_path = Some(worktree);
        let mut unknown = session(3);
        unknown.project_path = None;
        let store = store(&[first, second, unknown]);
        let report = Report::build(&store, &Filter::none(), GroupBy::Repo).unwrap();
        assert_eq!(report.buckets.len(), 2);
        assert_eq!(report.buckets[0].counts.session_count, 2);
        assert_eq!(report.buckets[1].label, "(no project)");
        let filter = Filter::none().with_provider(ProviderKind::Codex);
        let filtered = Report::build(&store, &filter, GroupBy::Repo).unwrap();
        assert_eq!(filtered.totals.counts.session_count, 2);
    }

    #[test]
    fn empty_filters_and_undated_sessions_keep_honest_counts_and_missing_bounds() {
        let mut session = session(0);
        session.date_began = None;
        session.date_last_used = None;
        let store = store(&[session]);
        let report = Report::build(&store, &Filter::none(), GroupBy::Day).unwrap();
        assert_eq!(report.buckets[0].label, "(undated)");
        assert_eq!(report.totals.counts.attributed_days, 0);
        assert_eq!(report.totals.session_span_seconds, None);
        let empty = Report::build(
            &store,
            &Filter::none().with_provider(ProviderKind::Fake),
            GroupBy::None,
        )
        .unwrap();
        assert!(empty.buckets.is_empty());
        assert_eq!(empty.totals.counts, Counts::default());
    }

    #[test]
    fn reports_never_read_preview_payloads_and_reject_silent_text_search_changes() {
        let store = store(&[session(1)]);
        assert!(Report::build(&store, &Filter::none().with_text("text"), GroupBy::Day).is_err());
        let report = Report::build(&store, &Filter::none(), GroupBy::None).unwrap();
        let mut bytes = Vec::new();
        report.write_to(&mut bytes, Format::Json).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(value.get("preview_messages").is_none());
        assert!(value["buckets"][0].get("sessions").is_none());
        assert_eq!(value["totals"]["message_count"], 2);
        assert_eq!(value["buckets"][0]["session_count"], 1);
    }

    #[test]
    fn integer_overflow_is_reported_instead_of_wrapping_counts() {
        let store = store(&[session(1), session(2)]);
        store
            .connection()
            .execute(
                "UPDATE session_metadata SET message_count = ?1 WHERE id = 'session-1'",
                [i64::MAX],
            )
            .unwrap();
        assert!(Report::build(&store, &Filter::none(), GroupBy::None).is_err());
    }

    #[test]
    fn rendered_project_labels_cannot_inject_terminal_controls_or_markdown_headings() {
        let mut session = session(1);
        session.project_path = Some("/project/\u{1b}[31mred\n# heading*".into());
        let report = Report::build(&store(&[session]), &Filter::none(), GroupBy::Project).unwrap();
        for format in [Format::Text, Format::Markdown] {
            let mut bytes = Vec::new();
            report.write_to(&mut bytes, format).unwrap();
            let rendered = String::from_utf8(bytes).unwrap();
            assert!(!rendered.contains('\u{1b}'));
            assert!(!rendered.contains("\n# heading"));
            if matches!(format, Format::Markdown) {
                assert!(rendered.contains("\\# heading\\*"));
            }
        }
    }
}
