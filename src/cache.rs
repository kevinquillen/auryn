//! Disposable, private SQLite index of parsed session summaries.

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, params};

use crate::models::{ProviderKind, Session};

type Progress<'a> = Box<dyn FnMut(&Session) + 'a>;

struct Pending {
    key: String,
    source: String,
    fingerprint: String,
    session: String,
    used_seconds: Option<i64>,
    used_nanos: Option<u32>,
    name: Option<String>,
}

/// Reuses unchanged summaries while leaving conversation files authoritative.
pub struct SessionCache<'a> {
    connection: Option<Connection>,
    scope: String,
    pending: Vec<Pending>,
    pending_bytes: usize,
    progress: Option<Progress<'a>>,
    cancelled: Arc<AtomicBool>,
    warning: Option<String>,
}

impl<'a> SessionCache<'a> {
    /// Opens a private database, rebuilding a corrupt database when necessary.
    pub fn open(path: &Path, scope: String) -> anyhow::Result<Self> {
        let connection = open_connection(path)?;
        Ok(Self {
            connection: Some(connection),
            scope,
            ..Self::disabled()
        })
    }

    /// Builds a scan context that never reads or writes a persistent cache.
    pub fn disabled() -> Self {
        Self {
            connection: None,
            scope: String::new(),
            pending: Vec::new(),
            pending_bytes: 0,
            progress: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            warning: None,
        }
    }

    pub fn set_progress(&mut self, progress: impl FnMut(&Session) + 'a) {
        self.progress = Some(Box::new(progress));
    }

    pub fn set_cancellation(&mut self, cancelled: Arc<AtomicBool>) {
        self.cancelled = cancelled;
    }

    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    /// Loads the last snapshot without walking or opening conversation files.
    pub fn load(&self) -> rusqlite::Result<Vec<Session>> {
        let mut sessions = Vec::new();
        self.visit_cached(&mut |session| sessions.push(session))?;
        Ok(sessions)
    }

    /// Replays summaries in recency order without collecting the cached history.
    pub fn visit_cached(&self, visit: &mut dyn FnMut(Session)) -> rusqlite::Result<()> {
        let Some(connection) = &self.connection else {
            return Ok(());
        };
        let mut statement = connection.prepare(
            "SELECT session FROM session_cache_v1 WHERE scope = ?1 AND session IS NOT NULL
             ORDER BY used_seconds DESC, used_nanos DESC, name ASC, key ASC",
        )?;
        let rows = statement.query_map([&self.scope], |row| row.get::<_, String>(0))?;
        for row in rows {
            if self.cancelled() {
                break;
            }
            if let Ok(session) = serde_json::from_str(&row?) {
                visit(session);
            }
        }
        Ok(())
    }

    /// Parses only changed sources, including provider-specific supporting files.
    pub fn parse(
        &mut self,
        provider: ProviderKind,
        path: &Path,
        dependencies: &[PathBuf],
        parse: impl FnOnce() -> Option<Session>,
    ) -> Option<Session> {
        let absolute = self
            .connection
            .as_ref()
            .and_then(|_| std::path::absolute(path).ok());
        let key = absolute
            .as_ref()
            .and_then(|path| serde_json::to_string(&(provider, path)).ok());
        let before = self
            .connection
            .as_ref()
            .and_then(|_| fingerprint(path, dependencies));
        let cached = key.as_deref().zip(before.as_deref()).and_then(|(key, fingerprint)| {
            let connection = self.connection.as_ref()?;
            connection
                .prepare_cached(
                    "SELECT session FROM session_cache_v1 WHERE scope = ?1 AND key = ?2 AND fingerprint = ?3",
                )
                .ok()?
                .query_row(params![self.scope, key, fingerprint], |row| row.get::<_, String>(0))
                .optional()
                .ok()?
                .and_then(|raw| serde_json::from_str::<Option<Session>>(&raw).ok())
        });
        let reused = cached.is_some();
        let session = if let Some(cached) = cached {
            cached
        } else {
            let session = parse();
            if self.connection.is_some()
                && before.is_some()
                && before == fingerprint(path, dependencies)
                && let (Some(key), Some(source), Some(fingerprint), Ok(raw)) = (
                    key,
                    absolute.and_then(|path| serde_json::to_string(&path).ok()),
                    before,
                    serde_json::to_string(&session),
                )
            {
                if self.pending_bytes.saturating_add(raw.len()) > 8 * 1024 * 1024 {
                    self.flush();
                }
                self.pending_bytes += raw.len();
                self.pending.push(Pending {
                    key,
                    source,
                    fingerprint,
                    session: raw,
                    used_seconds: session
                        .as_ref()
                        .and_then(|s| s.date_last_used.map(|d| d.timestamp())),
                    used_nanos: session
                        .as_ref()
                        .and_then(|s| s.date_last_used.map(|d| d.timestamp_subsec_nanos())),
                    name: session.as_ref().map(|s| s.session_name.clone()),
                });
                if self.pending.len() >= 128 || self.pending_bytes >= 8 * 1024 * 1024 {
                    self.flush();
                }
            }
            session
        };
        if !reused
            && let Some(session) = &session
            && let Some(progress) = &mut self.progress
        {
            progress(session);
        }
        session
    }

    /// Commits changed summaries and removes only sources confirmed deleted.
    pub fn finish(&mut self) {
        self.flush();
        if let Err(error) = self.prune_deleted() {
            self.warning = Some(error.to_string());
        }
    }

    fn flush(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        if pending.is_empty() {
            return;
        }
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        let result = (|| -> rusqlite::Result<()> {
            let transaction = connection.transaction()?;
            for entry in pending {
                transaction.execute(
                    "INSERT INTO session_cache_v1 (scope, key, source, fingerprint, session, used_seconds, used_nanos, name)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT (scope, key) DO UPDATE SET
                     source = excluded.source, fingerprint = excluded.fingerprint, session = excluded.session,
                     used_seconds = excluded.used_seconds, used_nanos = excluded.used_nanos, name = excluded.name",
                    params![self.scope, entry.key, entry.source, entry.fingerprint, entry.session, entry.used_seconds, entry.used_nanos, entry.name],
                )?;
            }
            transaction.commit()
        })();
        if let Err(error) = result {
            self.warning = Some(error.to_string());
            self.connection = None;
        }
    }

    fn prune_deleted(&mut self) -> rusqlite::Result<()> {
        let Some(connection) = self.connection.as_mut() else {
            return Ok(());
        };
        let sources = {
            let mut statement =
                connection.prepare("SELECT key, source FROM session_cache_v1 WHERE scope = ?1")?;
            statement
                .query_map([&self.scope], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let transaction = connection.transaction()?;
        for (key, source) in sources {
            if let Ok(path) = serde_json::from_str::<PathBuf>(&source)
                && let Err(error) = fs::metadata(path)
                && error.kind() == std::io::ErrorKind::NotFound
            {
                transaction.execute(
                    "DELETE FROM session_cache_v1 WHERE scope = ?1 AND key = ?2",
                    params![self.scope, key],
                )?;
            }
        }
        transaction.execute(
            "DELETE FROM session_cache_v1 WHERE scope != ?1",
            [&self.scope],
        )?;
        transaction.commit()
    }
}

pub(crate) fn open_connection(path: &Path) -> anyhow::Result<Connection> {
    let path = secure_file(path)?;
    match open_database(&path) {
        Ok(connection) => Ok(connection),
        Err(error)
            if matches!(
                error.sqlite_error_code(),
                Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
            ) =>
        {
            fs::remove_file(&path)?;
            secure_file(&path)?;
            Ok(open_database(&path)?)
        }
        Err(error) => Err(error.into()),
    }
}

fn open_database(path: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(Duration::from_millis(100))?;
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    connection.execute_batch(
        "PRAGMA trusted_schema = OFF;
         CREATE TABLE IF NOT EXISTS session_cache_v1 (
             scope TEXT NOT NULL,
             key TEXT NOT NULL,
             source TEXT NOT NULL,
             fingerprint TEXT NOT NULL,
             session TEXT,
             used_seconds INTEGER,
             used_nanos INTEGER,
             name TEXT,
             PRIMARY KEY (scope, key)
         );",
    )?;
    let has_recency = connection
        .prepare("PRAGMA table_info(session_cache_v1)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .any(|name| name == "used_seconds");
    if !has_recency {
        connection.execute_batch(
            "BEGIN IMMEDIATE;
             DELETE FROM session_cache_v1;
             ALTER TABLE session_cache_v1 ADD COLUMN used_seconds INTEGER;
             ALTER TABLE session_cache_v1 ADD COLUMN used_nanos INTEGER;
             ALTER TABLE session_cache_v1 ADD COLUMN name TEXT;
             COMMIT;",
        )?;
    }
    connection.execute_batch(
        "CREATE INDEX IF NOT EXISTS session_cache_recency
         ON session_cache_v1(scope, used_seconds DESC, used_nanos DESC, name ASC, key ASC);",
    )?;
    Ok(connection)
}

/// Validates the cache itself before resolving platform aliases in its ancestors.
fn secure_file(path: &Path) -> std::io::Result<PathBuf> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cache needs a parent directory",
        )
    })?;
    let filename = path.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "cache needs a filename")
    })?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(parent)?;
    if !fs::symlink_metadata(parent)?.file_type().is_dir() {
        return Err(std::io::Error::other(
            "cache directory must not be a symlink",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() {
        return Err(std::io::Error::other("cache must be a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.nlink() != 1 || metadata.uid() != fs::metadata(parent)?.uid() {
            return Err(std::io::Error::other(
                "cache has unsafe ownership or hard links",
            ));
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(parent.canonicalize()?.join(filename))
}

fn fingerprint(path: &Path, dependencies: &[PathBuf]) -> Option<String> {
    let mut parts = Vec::new();
    for path in std::iter::once(path).chain(dependencies.iter().map(PathBuf::as_path)) {
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                parts.push("missing".to_string());
                continue;
            }
            Err(_) => return None,
        };
        let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        let mut part = format!("{}:{}", metadata.len(), modified.as_nanos());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            part.push_str(&format!(
                ":{}:{}:{}:{}",
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec()
            ));
        }
        parts.push(part);
    }
    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::models::{MessagePreview, Role};
    use crate::providers::{Provider, fake::FakeProvider};

    #[test]
    fn legacy_cache_is_rebuilt_without_touching_conversation_files() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("conversation.jsonl");
        fs::write(&source, "conversation contents").unwrap();
        let path = dir.path().join("cache/sessions.sqlite3");
        fs::create_dir(path.parent().unwrap()).unwrap();
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch(
            "CREATE TABLE session_cache_v1 (
                scope TEXT NOT NULL, key TEXT NOT NULL, source TEXT NOT NULL,
                fingerprint TEXT NOT NULL, session TEXT, PRIMARY KEY (scope, key)
             );
             INSERT INTO session_cache_v1 VALUES ('scope', 'key', 'source', 'fingerprint', 'null');",
        ).unwrap();
        drop(connection);
        let mut cache = SessionCache::open(&path, "scope".to_string()).unwrap();
        assert!(cache.load().unwrap().is_empty());
        let session = FakeProvider::new(None)
            .scan(&AppConfig::default())
            .unwrap()
            .remove(0);
        cache.parse(ProviderKind::Fake, &source, &[], || Some(session.clone()));
        cache.finish();
        assert_eq!(cache.load().unwrap(), vec![session]);
        assert_eq!(fs::read_to_string(source).unwrap(), "conversation contents");
    }

    #[test]
    fn cached_cursor_orders_fractional_dates_and_can_stop_after_one_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache/sessions.sqlite3");
        let mut cache = SessionCache::open(&path, "scope".to_string()).unwrap();
        let template = FakeProvider::new(None)
            .scan(&AppConfig::default())
            .unwrap()
            .remove(0);
        for (index, date) in [None, Some(1), Some(2), Some(2)].into_iter().enumerate() {
            let source = dir.path().join(format!("{index}.json"));
            fs::write(&source, "source").unwrap();
            let mut session = template.clone();
            session.id = index.to_string();
            session.session_name = if index == 2 { "B" } else { "A" }.to_string();
            session.date_last_used =
                date.map(|nanos| chrono::DateTime::from_timestamp(100, nanos).unwrap());
            cache.parse(ProviderKind::Fake, &source, &[], || Some(session));
        }
        cache.finish();
        cache
            .connection
            .as_ref()
            .unwrap()
            .execute_batch(
                "INSERT INTO session_cache_v1 (scope, key, source, fingerprint, session)
             VALUES ('scope', 'sql-null', 'source', 'fingerprint', NULL),
                    ('scope', 'invalid-json', 'source', 'fingerprint', 'invalid');",
            )
            .unwrap();
        assert_eq!(
            cache
                .load()
                .unwrap()
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            ["3", "2", "1", "0"]
        );
        let plan: String = cache
            .connection
            .as_ref()
            .unwrap()
            .query_row(
                "EXPLAIN QUERY PLAN SELECT session FROM session_cache_v1 WHERE scope = ?1 AND session IS NOT NULL
             ORDER BY used_seconds DESC, used_nanos DESC, name ASC, key ASC",
                ["scope"],
                |row| row.get(3),
            )
            .unwrap();
        assert!(plan.contains("session_cache_recency"), "{plan}");
        let cancelled = Arc::new(AtomicBool::new(false));
        cache.set_cancellation(Arc::clone(&cancelled));
        let mut visited = Vec::new();
        cache
            .visit_cached(&mut |session| {
                visited.push(session.id);
                cancelled.store(true, Ordering::Relaxed);
            })
            .unwrap();
        assert_eq!(visited, ["3"]);
    }

    #[test]
    fn pending_preview_bytes_are_flushed_before_the_record_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = SessionCache::open(
            &dir.path().join("cache/sessions.sqlite3"),
            "scope".to_string(),
        )
        .unwrap();
        let mut session = FakeProvider::new(None)
            .scan(&AppConfig::default())
            .unwrap()
            .remove(0);
        session.preview_messages[0].content = "x".repeat(5 * 1024 * 1024);
        for index in 0..2 {
            let source = dir.path().join(format!("{index}.json"));
            fs::write(&source, "source").unwrap();
            cache.parse(ProviderKind::Fake, &source, &[], || Some(session.clone()));
        }
        assert_eq!(cache.pending.len(), 1);
        assert!(cache.pending_bytes < 8 * 1024 * 1024);
        assert_eq!(cache.load().unwrap().len(), 1);
        cache.finish();
        assert_eq!(cache.load().unwrap().len(), 2);
    }

    #[test]
    fn full_database_rolls_back_and_disables_persistence_without_losing_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("conversation.jsonl");
        let database = dir.path().join("cache/sessions.sqlite3");
        fs::write(&source, "original").unwrap();
        let mut original = FakeProvider::new(None)
            .scan(&AppConfig::default())
            .unwrap()
            .remove(0);
        original.source_path = source.clone();
        let mut cache = SessionCache::open(&database, "test".to_string()).unwrap();
        cache.parse(ProviderKind::Fake, &source, &[], || Some(original.clone()));
        cache.finish();
        assert!(cache.warning().is_none(), "{:?}", cache.warning());

        let connection = cache.connection.as_ref().unwrap();
        let pages: u32 = connection
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        connection
            .pragma_update(None, "max_page_count", pages)
            .unwrap();
        fs::write(&source, "larger conversation").unwrap();
        let mut updated = original.clone();
        updated.preview_messages = (0..6)
            .map(|_| MessagePreview {
                role: Role::User,
                content: "x".repeat(2000),
                timestamp: None,
            })
            .collect();
        assert_eq!(
            cache.parse(ProviderKind::Fake, &source, &[], || Some(updated.clone())),
            Some(updated.clone())
        );
        cache.finish();
        assert!(cache.warning().unwrap().contains("full"));
        assert!(cache.connection.is_none());
        assert_eq!(
            cache.parse(ProviderKind::Fake, &source, &[], || Some(updated.clone())),
            Some(updated.clone())
        );
        assert_eq!(fs::read_to_string(&source).unwrap(), "larger conversation");
        drop(cache);

        let mut cache = SessionCache::open(&database, "test".to_string()).unwrap();
        assert_eq!(cache.load().unwrap(), vec![original]);
        cache.parse(ProviderKind::Fake, &source, &[], || Some(updated.clone()));
        cache.finish();
        assert!(cache.warning().is_none(), "{:?}", cache.warning());
        assert_eq!(cache.load().unwrap(), vec![updated]);
    }
}
