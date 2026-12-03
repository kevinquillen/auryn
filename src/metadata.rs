//! Queryable metadata snapshots, published only after a complete provider scan.

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use chrono::{DateTime, Utc};
use rusqlite::{
    Connection, OptionalExtension, Row, TransactionBehavior, params, params_from_iter, types::Value,
};

use crate::models::{DateField, Session, SessionMetadata};
use crate::search::Filter;

const COLUMNS: &str = "id, provider, native_id, name, project_path, began_seconds, began_nanos, used_seconds, used_nanos, message_count, source_path";
const ORDER: &str = " ORDER BY used_seconds DESC, used_nanos DESC, name ASC, id ASC";
const SCHEMA: &str = "
    CREATE TABLE session_metadata (
        scope TEXT NOT NULL, id TEXT NOT NULL, provider TEXT NOT NULL,
        native_id TEXT NOT NULL, name TEXT NOT NULL, project_path TEXT, project_key TEXT,
        began_seconds INTEGER, began_nanos INTEGER, used_seconds INTEGER, used_nanos INTEGER,
        message_count INTEGER NOT NULL CHECK(message_count >= 0), source_path TEXT NOT NULL,
        PRIMARY KEY(scope, id)
    ) WITHOUT ROWID;
    CREATE TABLE metadata_snapshots (
        singleton INTEGER PRIMARY KEY CHECK(singleton = 1), scope TEXT NOT NULL, revision INTEGER NOT NULL,
        completed_seconds INTEGER NOT NULL, completed_nanos INTEGER NOT NULL,
        session_count INTEGER NOT NULL
    ) WITHOUT ROWID;
    CREATE INDEX metadata_recency ON session_metadata(scope, used_seconds DESC, used_nanos DESC, name, id);
    CREATE INDEX metadata_provider ON session_metadata(scope, provider, used_seconds DESC, used_nanos DESC, name, id);
    CREATE INDEX metadata_project ON session_metadata(scope, project_key, used_seconds DESC, used_nanos DESC, name, id);
    CREATE INDEX metadata_project_provider ON session_metadata(scope, project_key, provider, used_seconds DESC, used_nanos DESC, name, id);
    CREATE INDEX metadata_used ON session_metadata(scope, COALESCE(used_seconds, began_seconds), COALESCE(used_nanos, began_nanos));
    CREATE INDEX metadata_began ON session_metadata(scope, COALESCE(began_seconds, used_seconds), COALESCE(began_nanos, used_nanos));
    PRAGMA user_version = 1;
";

/// Describes the last complete snapshot, including an intentionally empty scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub revision: i64,
    pub completed_at: DateTime<Utc>,
    pub session_count: usize,
}

/// Reads metadata independently of preview payloads and in-progress indexing.
pub struct MetadataStore {
    connection: Connection,
    scope: String,
}

impl MetadataStore {
    pub fn open(path: &Path, scope: String) -> anyhow::Result<Self> {
        Self::initialize(crate::cache::open_connection(path)?, scope, false)
    }

    /// Keeps metadata entirely in memory when persistence is disabled or unavailable.
    pub fn memory(scope: String) -> anyhow::Result<Self> {
        Self::initialize(Connection::open_in_memory()?, scope, true)
    }

    fn initialize(mut connection: Connection, scope: String, memory: bool) -> anyhow::Result<Self> {
        connection.execute_batch(if memory {
            "PRAGMA trusted_schema = OFF; PRAGMA temp_store = MEMORY;"
        } else {
            "PRAGMA trusted_schema = OFF; PRAGMA temp_store = FILE;"
        })?;
        let version: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            version <= 1,
            "metadata schema {version} is newer than this Auryn version supports"
        );
        if version == 0 {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let version: u32 =
                transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
            ensure!(
                version <= 1,
                "metadata schema {version} is newer than this Auryn version supports"
            );
            if version == 0 {
                transaction.execute_batch(SCHEMA)?;
            }
            transaction.commit()?;
        }
        Ok(Self { connection, scope })
    }

    pub fn snapshot(&self) -> anyhow::Result<Option<Snapshot>> {
        Ok(self.connection.query_row(
            "SELECT revision, completed_seconds, completed_nanos, session_count FROM metadata_snapshots WHERE scope = ?1",
            [&self.scope], |row| Ok(Snapshot {
                revision: row.get(0)?,
                completed_at: date(row, 1, 2)?.ok_or(rusqlite::Error::InvalidQuery)?,
                session_count: number(row, 3)?,
            }),
        ).optional()?)
    }

    /// Keeps a report's snapshot marker and multiple queries on the same committed revision.
    pub fn read_snapshot<T>(
        &self,
        read: impl FnOnce(&Self, Option<Snapshot>) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let transaction = self.connection.unchecked_transaction()?;
        let result = read(self, self.snapshot()?)?;
        transaction.commit()?;
        Ok(result)
    }

    /// Starts private staging; dropping the refresh leaves the published snapshot intact.
    pub fn begin_refresh(&mut self) -> anyhow::Result<Refresh<'_>> {
        let revision = self
            .connection
            .query_row(
                "SELECT revision FROM metadata_snapshots WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0);
        self.connection.execute_batch(
            "DROP TABLE IF EXISTS temp.metadata_stage;
             CREATE TEMP TABLE metadata_stage (
                position INTEGER PRIMARY KEY, id TEXT NOT NULL, provider TEXT NOT NULL,
                native_id TEXT NOT NULL, name TEXT NOT NULL, project_path TEXT, project_key TEXT,
                began_seconds INTEGER, began_nanos INTEGER, used_seconds INTEGER, used_nanos INTEGER,
                message_count INTEGER NOT NULL, source_path TEXT NOT NULL, lineage TEXT
             );",
        )?;
        Ok(Refresh {
            store: self,
            revision,
            pending: Vec::new(),
            bytes: 0,
            failed: false,
        })
    }

    pub fn count(&self, filter: &Filter) -> anyhow::Result<usize> {
        let (clause, values) = self.where_clause(filter)?;
        Ok(self.connection.query_row(
            &format!("SELECT COUNT(*) FROM session_metadata{clause}"),
            params_from_iter(values),
            |row| number(row, 0),
        )?)
    }

    /// Streams matching metadata in recency order; the caller can stop without reading the rest.
    pub fn visit(
        &self,
        filter: &Filter,
        visit: &mut dyn FnMut(SessionMetadata) -> ControlFlow<()>,
    ) -> anyhow::Result<()> {
        let (clause, values) = self.where_clause(filter)?;
        let mut statement = self.connection.prepare(&format!(
            "SELECT {COLUMNS} FROM session_metadata{clause}{ORDER}"
        ))?;
        let rows = statement.query_map(params_from_iter(values), decode)?;
        for row in rows {
            if visit(row?).is_break() {
                break;
            }
        }
        Ok(())
    }

    /// Returns a bounded metadata page, using the same ordering and filters as streaming reads.
    pub fn page(
        &self,
        filter: &Filter,
        limit: usize,
        offset: usize,
    ) -> anyhow::Result<Vec<SessionMetadata>> {
        ensure!(limit <= 1000, "metadata pages are limited to 1000 sessions");
        let (clause, mut values) = self.where_clause(filter)?;
        values.push(Value::Integer(limit.try_into()?));
        values.push(Value::Integer(offset.try_into()?));
        let mut statement = self.connection.prepare(&format!(
            "WITH page AS MATERIALIZED (
                SELECT scope, id FROM session_metadata{clause}{ORDER} LIMIT ? OFFSET ?
             ) SELECT {COLUMNS} FROM page JOIN session_metadata USING(scope, id){ORDER}"
        ))?;
        Ok(statement
            .query_map(params_from_iter(values), decode)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub(crate) fn connection(&self) -> &Connection {
        &self.connection
    }

    pub(crate) fn where_clause(&self, filter: &Filter) -> anyhow::Result<(String, Vec<Value>)> {
        ensure!(
            !filter.has_text(),
            "metadata queries do not support fuzzy text search"
        );
        let mut clause = " WHERE scope = ?".to_string();
        let mut values = vec![Value::Text(self.scope.clone())];
        if let Some(provider) = filter.provider {
            clause.push_str(" AND provider = ?");
            values.push(Value::Text(provider.as_str().to_string()));
        }
        if let Some(project) = &filter.project {
            clause.push_str(" AND project_key = ?");
            values.push(Value::Text(path_text(
                &project.components().collect::<PathBuf>(),
            )?));
        }
        let (seconds, nanos) = match filter.date_field {
            DateField::LastUsed => (
                "COALESCE(used_seconds, began_seconds)",
                "COALESCE(used_nanos, began_nanos)",
            ),
            DateField::Began => (
                "COALESCE(began_seconds, used_seconds)",
                "COALESCE(began_nanos, used_nanos)",
            ),
        };
        for (bound, second_operator, nano_operator) in
            [(filter.since, ">=", ">="), (filter.until, "<=", "<")]
        {
            if let Some(bound) = bound {
                clause.push_str(&format!(" AND {seconds} {second_operator} ? AND ({seconds} != ? OR {nanos} {nano_operator} ?)"));
                values.push(Value::Integer(bound.timestamp()));
                values.push(Value::Integer(bound.timestamp()));
                values.push(Value::Integer(bound.timestamp_subsec_nanos().into()));
            }
        }
        Ok((clause, values))
    }
}

struct Pending {
    metadata: SessionMetadata,
    project_key: Option<String>,
    lineage: Option<String>,
}

/// Collects only bounded metadata batches and publishes one canonical snapshot atomically.
pub struct Refresh<'a> {
    store: &'a mut MetadataStore,
    revision: i64,
    pending: Vec<Pending>,
    bytes: usize,
    failed: bool,
}

impl Refresh<'_> {
    pub fn push(&mut self, session: &Session) -> anyhow::Result<()> {
        self.push_metadata(SessionMetadata::from(session))
    }

    /// Stages owned metadata without manufacturing a session or retaining preview text.
    pub fn push_metadata(&mut self, metadata: SessionMetadata) -> anyhow::Result<()> {
        let result = self.push_inner(metadata);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn push_inner(&mut self, metadata: SessionMetadata) -> anyhow::Result<()> {
        ensure!(!self.failed, "metadata refresh already failed");
        let project_key = metadata
            .project_path
            .as_ref()
            .map(|path| path_text(&path.components().collect::<PathBuf>()))
            .transpose()?;
        let lineage = crate::providers::session_group_fields(
            metadata.provider,
            metadata.project_path.as_deref(),
            metadata.date_began,
        )
        .map(|group| serde_json::to_string(&group))
        .transpose()?;
        self.bytes += metadata.id.len()
            + metadata.provider_session_id.len()
            + metadata.session_name.len()
            + metadata.source_path.as_os_str().len()
            + project_key.as_ref().map_or(0, String::len)
            + metadata
                .project_path
                .as_ref()
                .map_or(0, |path| path.as_os_str().len())
            + lineage.as_ref().map_or(0, String::len);
        self.pending.push(Pending {
            metadata,
            project_key,
            lineage,
        });
        if self.pending.len() >= 128 || self.bytes >= 512 * 1024 {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> anyhow::Result<()> {
        let transaction = self.store.connection.transaction()?;
        {
            let mut insert = transaction.prepare_cached(
                "INSERT INTO temp.metadata_stage (id, provider, native_id, name, project_path, project_key, began_seconds, began_nanos, used_seconds, used_nanos, message_count, source_path, lineage)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            )?;
            for pending in self.pending.drain(..) {
                let m = pending.metadata;
                insert.execute(params![
                    m.id,
                    m.provider.as_str(),
                    m.provider_session_id,
                    m.session_name,
                    m.project_path.as_deref().map(path_text).transpose()?,
                    pending.project_key,
                    m.date_began.map(|d| d.timestamp()),
                    m.date_began.map(|d| d.timestamp_subsec_nanos()),
                    m.date_last_used.map(|d| d.timestamp()),
                    m.date_last_used.map(|d| d.timestamp_subsec_nanos()),
                    i64::try_from(m.message_count)?,
                    path_text(&m.source_path)?,
                    pending.lineage
                ])?;
            }
        }
        transaction.commit()?;
        self.bytes = 0;
        Ok(())
    }

    /// Rejects publication if another refresh has replaced the snapshot since this scan began.
    pub fn publish(mut self) -> anyhow::Result<Snapshot> {
        ensure!(!self.failed, "cannot publish a failed metadata refresh");
        self.flush()?;
        self.store.connection.execute_batch(
            "DROP TABLE IF EXISTS temp.metadata_canonical;
             CREATE TEMP TABLE metadata_canonical AS
             WITH forks AS (
                SELECT *, ROW_NUMBER() OVER (
                    PARTITION BY lineage, CASE WHEN lineage IS NULL THEN position ELSE 0 END
                    ORDER BY used_seconds DESC, used_nanos DESC, position
                ) AS fork_rank FROM temp.metadata_stage
             ), ids AS (
                SELECT *, ROW_NUMBER() OVER (
                    PARTITION BY id ORDER BY used_seconds DESC, used_nanos DESC, name, position
                ) AS id_rank FROM forks WHERE fork_rank = 1
             )
             SELECT id, provider, native_id, name, project_path, project_key, began_seconds, began_nanos,
                used_seconds, used_nanos, message_count, source_path FROM ids WHERE id_rank = 1;
             CREATE UNIQUE INDEX temp.canonical_id ON metadata_canonical(id);",
        )?;
        let transaction = self
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let revision: i64 = transaction
            .query_row(
                "SELECT revision FROM metadata_snapshots WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0);
        ensure!(
            revision == self.revision,
            "another refresh published metadata; retry this scan"
        );
        let count =
            transaction.query_row("SELECT COUNT(*) FROM temp.metadata_canonical", [], |row| {
                number(row, 0)
            })?;
        transaction.execute(
            "DELETE FROM session_metadata WHERE scope != ?1
             OR NOT EXISTS (SELECT 1 FROM temp.metadata_canonical WHERE id = session_metadata.id)",
            [&self.store.scope],
        )?;
        transaction.execute(
            "INSERT INTO session_metadata (scope, id, provider, native_id, name, project_path, project_key, began_seconds, began_nanos, used_seconds, used_nanos, message_count, source_path)
             SELECT ?1, id, provider, native_id, name, project_path, project_key, began_seconds, began_nanos, used_seconds, used_nanos, message_count, source_path FROM temp.metadata_canonical WHERE true
             ON CONFLICT(scope, id) DO UPDATE SET
                provider = excluded.provider, native_id = excluded.native_id, name = excluded.name,
                project_path = excluded.project_path, project_key = excluded.project_key,
                began_seconds = excluded.began_seconds, began_nanos = excluded.began_nanos,
                used_seconds = excluded.used_seconds, used_nanos = excluded.used_nanos,
                message_count = excluded.message_count, source_path = excluded.source_path
             WHERE (session_metadata.provider, session_metadata.native_id, session_metadata.name, session_metadata.project_path, session_metadata.project_key, session_metadata.began_seconds, session_metadata.began_nanos, session_metadata.used_seconds, session_metadata.used_nanos, session_metadata.message_count, session_metadata.source_path)
                IS NOT (excluded.provider, excluded.native_id, excluded.name, excluded.project_path, excluded.project_key, excluded.began_seconds, excluded.began_nanos, excluded.used_seconds, excluded.used_nanos, excluded.message_count, excluded.source_path)",
            [&self.store.scope],
        )?;
        let next_revision = revision
            .checked_add(1)
            .context("metadata revision overflow")?;
        let completed_at = Utc::now();
        transaction.execute(
            "INSERT INTO metadata_snapshots (singleton, scope, revision, completed_seconds, completed_nanos, session_count)
             VALUES (1, ?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(singleton) DO UPDATE SET scope = excluded.scope, revision = excluded.revision, completed_seconds = excluded.completed_seconds,
                completed_nanos = excluded.completed_nanos, session_count = excluded.session_count",
            params![self.store.scope, next_revision, completed_at.timestamp(), completed_at.timestamp_subsec_nanos(), i64::try_from(count)?],
        )?;
        transaction.commit()?;
        Ok(Snapshot {
            revision: next_revision,
            completed_at,
            session_count: count,
        })
    }
}

fn path_text(path: &Path) -> anyhow::Result<String> {
    path.to_str()
        .map(str::to_string)
        .context("metadata paths must be valid UTF-8")
}

fn date(row: &Row<'_>, seconds: usize, nanos: usize) -> rusqlite::Result<Option<DateTime<Utc>>> {
    let seconds: Option<i64> = row.get(seconds)?;
    seconds
        .map(|seconds| {
            DateTime::from_timestamp(seconds, row.get(nanos)?).ok_or(rusqlite::Error::InvalidQuery)
        })
        .transpose()
}

fn decode(row: &Row<'_>) -> rusqlite::Result<SessionMetadata> {
    let provider: String = row.get(1)?;
    Ok(SessionMetadata {
        id: row.get(0)?,
        provider: provider
            .parse()
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        provider_session_id: row.get(2)?,
        session_name: row.get(3)?,
        project_path: row.get::<_, Option<String>>(4)?.map(PathBuf::from),
        date_began: date(row, 5, 6)?,
        date_last_used: date(row, 7, 8)?,
        message_count: number(row, 9)?,
        source_path: PathBuf::from(row.get::<_, String>(10)?),
    })
}

fn number(row: &Row<'_>, index: usize) -> rusqlite::Result<usize> {
    let value: i64 = row.get(index)?;
    value
        .try_into()
        .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::config::AppConfig;
    use crate::models::ProviderKind;
    use crate::providers::{Provider, fake::FakeProvider};

    fn template() -> Session {
        FakeProvider::new(None)
            .scan(&AppConfig::default())
            .unwrap()
            .remove(0)
    }

    #[test]
    fn sql_normalization_matches_collected_sessions_with_duplicates_and_forks() {
        let mut sessions = Vec::new();
        for index in 0..160 {
            let mut session = template();
            session.provider = if index % 3 == 0 {
                ProviderKind::Gemini
            } else {
                ProviderKind::Codex
            };
            session.id = format!(
                "{}:{}",
                session.provider.as_str(),
                if session.provider == ProviderKind::Gemini {
                    index
                } else {
                    index % 40
                }
            );
            session.session_name = format!("title-{index:03}");
            session.project_path = (index % 2 == 0).then(|| PathBuf::from("/project"));
            session.date_began =
                (index % 7 != 0).then(|| DateTime::from_timestamp(index / 10, 500).unwrap());
            session.date_last_used = (index % 5 != 0)
                .then(|| DateTime::from_timestamp(index % 20, index as u32).unwrap());
            session.source_path = PathBuf::from(format!("/sources/{index}"));
            sessions.push(session);
        }
        for reverse in [false, true] {
            if reverse {
                sessions.reverse();
            }
            let mut expected = sessions.clone();
            App::normalize_sessions(&mut expected);
            let mut store = MetadataStore::memory("scope".to_string()).unwrap();
            let mut refresh = store.begin_refresh().unwrap();
            for session in &sessions {
                refresh.push(session).unwrap();
            }
            refresh.publish().unwrap();
            let expected: Vec<_> = expected.iter().map(SessionMetadata::from).collect();
            assert_eq!(store.page(&Filter::none(), 1000, 0).unwrap(), expected);
        }
    }

    #[test]
    fn older_gemini_forks_are_promoted_after_the_previous_winner_disappears() {
        let mut older = template();
        older.provider = ProviderKind::Gemini;
        older.id = "gemini:older".to_string();
        older.date_began = DateTime::from_timestamp(100, 0);
        older.date_last_used = DateTime::from_timestamp(200, 0);
        let mut newer = older.clone();
        newer.id = "gemini:newer".to_string();
        newer.date_last_used = DateTime::from_timestamp(300, 0);
        let mut store = MetadataStore::memory("scope".to_string()).unwrap();
        let mut refresh = store.begin_refresh().unwrap();
        refresh.push(&newer).unwrap();
        refresh.push(&older).unwrap();
        refresh.publish().unwrap();
        assert_eq!(store.page(&Filter::none(), 10, 0).unwrap()[0].id, newer.id);
        let mut refresh = store.begin_refresh().unwrap();
        refresh.push(&older).unwrap();
        refresh.publish().unwrap();
        assert_eq!(
            store.page(&Filter::none(), 10, 0).unwrap(),
            vec![SessionMetadata::from(&older)]
        );
    }

    #[test]
    fn equal_date_gemini_forks_keep_discovery_order_within_the_same_start_second() {
        let mut first = template();
        first.provider = ProviderKind::Gemini;
        first.id = "gemini:first".to_string();
        first.session_name = "Z".to_string();
        first.date_began = DateTime::from_timestamp(100, 900);
        first.date_last_used = DateTime::from_timestamp(200, 0);
        let mut second = first.clone();
        second.id = "gemini:second".to_string();
        second.session_name = "A".to_string();
        second.date_began = DateTime::from_timestamp(100, 100);
        let mut store = MetadataStore::memory("scope".to_string()).unwrap();
        let mut refresh = store.begin_refresh().unwrap();
        refresh.push(&first).unwrap();
        refresh.push(&second).unwrap();
        refresh.publish().unwrap();
        assert_eq!(
            store.page(&Filter::none(), 10, 0).unwrap(),
            vec![SessionMetadata::from(&first)]
        );
    }

    #[test]
    fn selective_queries_use_metadata_indexes() {
        let store = MetadataStore::memory("scope".to_string()).unwrap();
        let date = DateTime::from_timestamp(100, 0);
        for (filter, index) in [
            (
                Filter::none().with_provider(ProviderKind::Codex),
                "metadata_provider",
            ),
            (
                Filter {
                    project: Some(PathBuf::from("/project")),
                    ..Filter::none()
                },
                "metadata_project",
            ),
            (
                Filter {
                    project: Some(PathBuf::from("/project")),
                    provider: Some(ProviderKind::Claude),
                    ..Filter::none()
                },
                "metadata_project_provider",
            ),
            (
                Filter {
                    since: date,
                    ..Filter::none()
                },
                "metadata_used",
            ),
            (
                Filter {
                    since: date,
                    date_field: DateField::Began,
                    ..Filter::none()
                },
                "metadata_began",
            ),
        ] {
            let (clause, values) = store.where_clause(&filter).unwrap();
            let mut statement = store
                .connection
                .prepare(&format!(
                    "EXPLAIN QUERY PLAN SELECT COUNT(*) FROM session_metadata{clause}"
                ))
                .unwrap();
            let plan = statement
                .query_map(params_from_iter(values), |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
                .join("; ");
            assert!(plan.contains(index), "{plan}");
            if filter.since.is_some() {
                assert!(
                    plan.contains("<expr>>?"),
                    "date bound did not constrain index search: {plan}"
                );
            }
        }
    }

    #[test]
    fn a_failed_staging_batch_cannot_publish_a_partial_snapshot() {
        let mut store = MetadataStore::memory("scope".to_string()).unwrap();
        let mut refresh = store.begin_refresh().unwrap();
        refresh.push(&template()).unwrap();
        refresh.publish().unwrap();
        let before = store.snapshot().unwrap();
        let mut refresh = store.begin_refresh().unwrap();
        refresh.store.connection.execute_batch(
            "CREATE TEMP TRIGGER reject_stage BEFORE INSERT ON metadata_stage BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
        ).unwrap();
        let session = template();
        for index in 0..128 {
            let result = refresh.push(&session);
            assert_eq!(result.is_err(), index == 127);
        }
        assert!(refresh.publish().is_err());
        assert_eq!(store.snapshot().unwrap(), before);
    }
}
