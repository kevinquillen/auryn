//! Application orchestration.
//!
//! [`App`] owns the loaded configuration and the active provider registry, and
//! exposes the high-level operations the CLI and (later) the TUI build on:
//! scanning every provider into a unified, sorted session list, and locating a
//! session by id for resume. It contains no provider-specific logic.

use std::process::Command;

use crate::cache::SessionCache;
use crate::config::AppConfig;
use crate::errors::{AurynError, Result};
use crate::export::Transcript;
use crate::metadata::{MetadataStore, Snapshot};
use crate::models::{ProviderKind, Session};
use crate::providers::{self, Provider};
use crate::search::Filter;

/// The running application: configuration plus the active providers.
pub struct App {
    config: AppConfig,
    providers: Vec<Box<dyn Provider>>,
}

impl App {
    /// Loads configuration and builds the provider registry.
    pub fn load() -> Result<App> {
        let config = AppConfig::load()?;
        Ok(App::with_config(config))
    }

    /// Builds an app around an explicit configuration. Useful for tests.
    pub fn with_config(config: AppConfig) -> App {
        let providers = providers::build_registry(&config);
        App { config, providers }
    }

    /// Read-only access to the active configuration.
    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    /// The providers Auryn will scan, in registry order.
    pub fn providers(&self) -> &[Box<dyn Provider>] {
        &self.providers
    }

    /// Scans every provider and returns one unified, sorted session list.
    ///
    /// A provider that fails to scan does not abort the whole operation; its
    /// error is collected and returned alongside the sessions that did load, so
    /// the caller can surface partial failures without losing good data.
    pub fn scan_all(&self) -> ScanOutcome {
        self.scan_cached(&mut SessionCache::disabled())
    }

    /// Scans incrementally using the provided index and progress callback.
    pub fn scan_cached(&self, cache: &mut SessionCache<'_>) -> ScanOutcome {
        let mut sessions = Vec::new();
        let mut errors = Vec::new();
        for provider in &self.providers {
            if cache.cancelled() {
                break;
            }
            match provider.scan_cached(&self.config, cache) {
                Ok(mut found) => sessions.append(&mut found),
                Err(err) => errors.push((provider.display_name(), err)),
            }
        }
        Self::normalize_sessions(&mut sessions);
        ScanOutcome { sessions, errors }
    }

    /// Streams provider results without retaining conversation previews in the app.
    pub fn visit_sessions(
        &self,
        cache: &mut SessionCache<'_>,
        visit: &mut dyn FnMut(Session),
    ) -> ScanSummary {
        let mut summary = ScanSummary::default();
        for provider in &self.providers {
            if cache.cancelled() {
                break;
            }
            if let Err(error) = provider.visit_sessions(&self.config, cache, &mut |session| {
                summary.session_count += 1;
                visit(session);
            }) {
                summary.errors.push((provider.display_name(), error));
            }
        }
        summary
    }

    /// Publishes queryable metadata only after an uncancelled, successful scan.
    pub fn index_sessions(
        &self,
        cache: &mut SessionCache<'_>,
        store: &mut MetadataStore,
        visit: &mut dyn FnMut(Session),
    ) -> (ScanSummary, anyhow::Result<Snapshot>) {
        let mut refresh = store.begin_refresh();
        let mut write_error = None;
        let summary = self.visit_sessions(cache, &mut |session| {
            if write_error.is_none()
                && let Ok(refresh) = &mut refresh
                && let Err(error) = refresh.push(&session)
            {
                write_error = Some(error);
            }
            visit(session);
        });
        let snapshot = if cache.cancelled() {
            Err(anyhow::anyhow!("metadata refresh cancelled"))
        } else {
            cache.finish();
            if cache.cancelled() {
                Err(anyhow::anyhow!("metadata refresh cancelled"))
            } else if !summary.errors.is_empty() {
                Err(anyhow::anyhow!(
                    "metadata not published because provider scanning was incomplete"
                ))
            } else if let Some(error) = write_error {
                Err(error)
            } else {
                refresh.and_then(|refresh| refresh.publish())
            }
        };
        (summary, snapshot)
    }

    /// Separates cache entries by parser version, settings, and resolved roots.
    pub fn cache_scope(&self) -> Result<String> {
        let roots: Vec<_> = self
            .providers
            .iter()
            .map(|provider| {
                (
                    provider.kind(),
                    provider
                        .default_root()
                        .and_then(|root| std::path::absolute(root).ok()),
                )
            })
            .collect();
        Ok(serde_json::to_string(&(
            env!("CARGO_PKG_VERSION"),
            3,
            &self.config,
            roots,
        ))?)
    }

    pub(crate) fn normalize_sessions(sessions: &mut Vec<Session>) {
        providers::normalize_sessions(sessions);
        sort_by_recency(sessions);
        dedup_by_id(sessions);
    }

    /// Scans every provider and applies `filter`, returning the sorted matches.
    pub fn scan_filtered(&self, filter: &Filter) -> ScanOutcome {
        let mut outcome = self.scan_all();
        outcome.sessions = filter.apply(outcome.sessions);
        outcome
    }

    /// Builds the native resume command for an already-loaded session, without
    /// re-scanning. The TUI uses this: it already holds the selected session.
    pub fn resume_command_for(&self, session: &Session) -> Result<Command> {
        let provider = self
            .providers
            .iter()
            .find(|p| p.kind() == session.provider)
            .ok_or_else(|| AurynError::UnknownSession(session.id.clone()))?;
        provider.resume_command(session, &self.config)
    }

    /// Builds the native resume command for a session id (the CLI path). The id
    /// must carry its provider prefix (e.g. `codex:abc-123`); the bare native id
    /// a provider prints is not enough, because the prefix is what selects the
    /// client to resume. Only that provider is scanned, so a resume does not
    /// re-parse the other providers' sessions.
    pub fn resume_command(&self, session_id: &str) -> Result<Command> {
        let (provider, session) = self.locate(session_id)?;
        provider.resume_command(&session, &self.config)
    }

    /// Reads a session's full conversation and bundles it with its metadata for
    /// export. Like resume, the id must carry its provider prefix, so only the
    /// owning provider is scanned.
    pub fn transcript(&self, session_id: &str) -> Result<Transcript> {
        let (provider, session) = self.locate(session_id)?;
        let messages = provider.read_messages(&session, &self.config)?;
        Ok(Transcript { session, messages })
    }

    /// Resolves a prefixed session id to its owning provider and the scanned
    /// session. The provider prefix selects which client to scan in O(1); the
    /// full id must then match exactly. Shared by resume and export.
    fn locate(&self, session_id: &str) -> Result<(&dyn Provider, Session)> {
        let kind = session_id
            .split_once(':')
            .and_then(|(prefix, _)| prefix.parse::<ProviderKind>().ok())
            .ok_or_else(|| AurynError::MalformedSessionId(session_id.to_string()))?;

        let provider = self
            .providers
            .iter()
            .find(|p| p.kind() == kind)
            .ok_or_else(|| AurynError::UnknownSession(session_id.to_string()))?;

        let sessions = provider.scan(&self.config)?;
        match sessions.into_iter().find(|s| s.id == session_id) {
            Some(session) => Ok((provider.as_ref(), session)),
            None => Err(AurynError::UnknownSession(session_id.to_string())),
        }
    }
}

/// The result of scanning all providers: the sessions found plus any
/// per-provider errors that did not abort the scan.
pub struct ScanOutcome {
    pub sessions: Vec<Session>,
    pub errors: Vec<(&'static str, AurynError)>,
}

/// Completion metadata for a streaming scan, without a retained session list.
#[derive(Default)]
pub struct ScanSummary {
    pub session_count: usize,
    pub errors: Vec<(&'static str, AurynError)>,
}

/// Sorts sessions most-recently-used first, with unknown dates sorted last and
/// ties broken by session name for stable, deterministic output.
fn sort_by_recency(sessions: &mut [Session]) {
    sessions.sort_by(Session::compare_recency);
}

/// Removes sessions whose Auryn id was already seen, keeping the first (the
/// most recent, since the list is recency-sorted). Guards against a provider
/// that writes more than one file for the same session id.
fn dedup_by_id(sessions: &mut Vec<Session>) {
    let mut seen = std::collections::HashSet::new();
    sessions.retain(|s| seen.insert(s.id.clone()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ProviderKind, Session};
    use chrono::{TimeZone, Utc};
    use std::path::PathBuf;

    fn session(name: &str, last_used: Option<i64>) -> Session {
        Session {
            id: name.to_string(),
            provider: ProviderKind::Fake,
            provider_session_id: name.to_string(),
            session_name: name.to_string(),
            project_path: None,
            date_began: None,
            date_last_used: last_used.map(|h| Utc.timestamp_opt(h, 0).unwrap()),
            message_count: 0,
            preview_messages: Vec::new(),
            source_path: PathBuf::from("/tmp/x"),
        }
    }

    #[test]
    fn incomplete_provider_scans_preserve_the_last_complete_metadata_snapshot() {
        struct FailedProvider;
        impl Provider for FailedProvider {
            fn kind(&self) -> ProviderKind {
                ProviderKind::Fake
            }
            fn display_name(&self) -> &'static str {
                "Failing"
            }
            fn scan(&self, _: &AppConfig) -> Result<Vec<Session>> {
                Err(AurynError::provider("Failing", "scan failed"))
            }
            fn resume_command(&self, _: &Session, _: &AppConfig) -> Result<Command> {
                unreachable!()
            }
            fn read_messages(
                &self,
                _: &Session,
                _: &AppConfig,
            ) -> Result<Vec<crate::models::MessagePreview>> {
                unreachable!()
            }
        }
        let mut store = MetadataStore::memory("scope".to_string()).unwrap();
        let mut refresh = store.begin_refresh().unwrap();
        refresh.push(&session("original", Some(100))).unwrap();
        refresh.publish().unwrap();
        let before = store.snapshot().unwrap();
        let app = App {
            config: AppConfig::default(),
            providers: vec![
                Box::new(crate::providers::fake::FakeProvider::new(None)),
                Box::new(FailedProvider),
            ],
        };
        let mut delivered = 0;
        let (summary, snapshot) =
            app.index_sessions(&mut SessionCache::disabled(), &mut store, &mut |_| {
                delivered += 1
            });
        assert_eq!(summary.errors.len(), 1);
        assert!(delivered > 0);
        assert!(snapshot.is_err());
        assert_eq!(store.snapshot().unwrap(), before);
        assert_eq!(
            store.page(&Filter::none(), 10, 0).unwrap()[0].id,
            "original"
        );
    }

    #[test]
    fn sort_orders_most_recent_first_and_nulls_last() {
        let mut sessions = vec![
            session("older", Some(100)),
            session("newest", Some(300)),
            session("undated", None),
            session("middle", Some(200)),
        ];
        sort_by_recency(&mut sessions);
        let order: Vec<_> = sessions.iter().map(|s| s.session_name.as_str()).collect();
        assert_eq!(order, ["newest", "middle", "older", "undated"]);
    }

    #[test]
    fn sort_breaks_ties_by_name() {
        let mut sessions = vec![session("zebra", Some(100)), session("alpha", Some(100))];
        sort_by_recency(&mut sessions);
        let order: Vec<_> = sessions.iter().map(|s| s.session_name.as_str()).collect();
        assert_eq!(order, ["alpha", "zebra"]);
    }

    #[test]
    fn dedup_keeps_first_occurrence_of_each_id() {
        // Two entries share an id (e.g. a provider's twin files); the second is
        // dropped. Recency sort runs first, so the survivor is the most recent.
        let mut sessions = vec![
            session("dup", Some(300)),
            session("unique", Some(200)),
            session("dup", Some(100)),
        ];
        sort_by_recency(&mut sessions);
        dedup_by_id(&mut sessions);
        assert_eq!(sessions.len(), 2);
        let ids: Vec<_> = sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["dup", "unique"]);
    }

    #[test]
    fn cached_snapshots_apply_gemini_fork_collapsing_without_affecting_other_providers() {
        let mut older = session("older fork", Some(100));
        older.provider = ProviderKind::Gemini;
        older.date_began = Some(Utc.timestamp_opt(50, 0).unwrap());
        let mut newer = older.clone();
        newer.id = "newer fork".to_string();
        newer.date_last_used = Some(Utc.timestamp_opt(200, 0).unwrap());
        let other = session("other provider", Some(150));
        let mut sessions = vec![older, newer.clone(), other.clone()];
        App::normalize_sessions(&mut sessions);
        assert_eq!(sessions, vec![newer, other]);
    }
}
