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
}

/// Reuses unchanged summaries while leaving conversation files authoritative.
pub struct SessionCache<'a> {
    connection: Option<Connection>,
    scope: String,
    pending: Vec<Pending>,
    progress: Option<Progress<'a>>,
    cancelled: Arc<AtomicBool>,
    warning: Option<String>,
}

impl<'a> SessionCache<'a> {
    /// Opens a private database, rebuilding a corrupt database when necessary.
    pub fn open(path: &Path, scope: String) -> anyhow::Result<Self> {
        let path = secure_file(path)?;
        let connection = match open_database(&path) {
            Ok(connection) => connection,
            Err(error)
                if matches!(
                    error.sqlite_error_code(),
                    Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
                ) =>
            {
                fs::remove_file(&path)?;
                secure_file(&path)?;
                open_database(&path)?
            }
            Err(error) => return Err(error.into()),
        };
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
        let Some(connection) = &self.connection else {
            return Ok(Vec::new());
        };
        let mut statement = connection.prepare(
            "SELECT session FROM session_cache_v1 WHERE scope = ?1 AND session IS NOT NULL",
        )?;
        let rows = statement.query_map([&self.scope], |row| row.get::<_, String>(0))?;
        let mut sessions = Vec::new();
        for row in rows {
            if let Ok(session) = serde_json::from_str(&row?) {
                sessions.push(session);
            }
        }
        Ok(sessions)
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
                self.pending.push(Pending {
                    key,
                    source,
                    fingerprint,
                    session: raw,
                });
                if self.pending.len() >= 128 {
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
                    "INSERT INTO session_cache_v1 (scope, key, source, fingerprint, session)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT (scope, key) DO UPDATE SET
                     source = excluded.source, fingerprint = excluded.fingerprint, session = excluded.session",
                    params![self.scope, entry.key, entry.source, entry.fingerprint, entry.session],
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
             PRIMARY KEY (scope, key)
         );",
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
