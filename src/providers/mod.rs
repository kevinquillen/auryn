//! Provider abstraction and registry.
//!
//! A [`Provider`] knows how to discover sessions for one AI coding tool and how
//! to build the native command that resumes one. The rest of Auryn -- the CLI,
//! the search index, and the TUI -- depends only on this trait and the
//! normalized [`Session`] model, never on a provider's on-disk format. New
//! providers are added by implementing this trait and registering them in
//! [`build_registry`]; no TUI or CLI code changes are required.

pub mod claude;
pub mod codex;
pub mod copilot;
pub mod fake;
pub mod gemini;
pub(crate) mod util;

use std::process::Command;

use crate::cache::SessionCache;
use crate::config::AppConfig;
use crate::errors::Result;
use crate::models::{MessagePreview, ProviderKind, Session};

/// Discovers and resumes sessions for a single AI coding tool.
pub trait Provider {
    /// Which tool this provider represents.
    fn kind(&self) -> ProviderKind;

    /// Human-facing name, e.g. for the session table and `doctor` output.
    fn display_name(&self) -> &'static str;

    /// The default location this provider scans, for diagnostics. `None` when
    /// the provider is synthetic or has no single root.
    fn default_root(&self) -> Option<std::path::PathBuf> {
        None
    }

    /// Discovers all sessions this provider can see. Implementations must treat
    /// session files as untrusted: tolerate malformed entries, bound file
    /// sizes, and never execute content found inside them.
    fn scan(&self, config: &AppConfig) -> Result<Vec<Session>>;

    /// Discovers sessions with an optional persistent index and progress sink.
    fn scan_cached(
        &self,
        config: &AppConfig,
        _cache: &mut SessionCache<'_>,
    ) -> Result<Vec<Session>> {
        self.scan(config)
    }

    /// Visits owned sessions as they are parsed. Providers override this to avoid
    /// collecting their history; the default preserves compatibility with scan-only providers.
    fn visit_sessions(
        &self,
        config: &AppConfig,
        cache: &mut SessionCache<'_>,
        visit: &mut dyn FnMut(Session),
    ) -> Result<()> {
        for session in self.scan_cached(config, cache)? {
            if cache.cancelled() {
                break;
            }
            visit(session);
        }
        Ok(())
    }

    /// Builds the native command that resumes `session`. Implementations must
    /// construct the command argument-by-argument and never invoke a shell.
    fn resume_command(&self, session: &Session, config: &AppConfig) -> Result<Command>;

    /// Reads the full, untruncated conversation for `session`, in chronological
    /// order, for export. Unlike the bounded preview built during [`scan`], this
    /// retains every readable turn. Implementations re-read the session's
    /// `source_path` and apply the same untrusted-input safeguards as `scan`.
    fn read_messages(&self, session: &Session, config: &AppConfig) -> Result<Vec<MessagePreview>>;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
pub(crate) struct SessionGroup(ProviderKind, String, i64);

/// Identifies sessions that native list rules present as a single conversation.
pub(crate) fn session_group(session: &Session) -> Option<SessionGroup> {
    session_group_fields(
        session.provider,
        session.project_path.as_deref(),
        session.date_began,
    )
}

pub(crate) fn session_group_fields(
    provider: ProviderKind,
    project: Option<&std::path::Path>,
    began: Option<chrono::DateTime<chrono::Utc>>,
) -> Option<SessionGroup> {
    if provider != ProviderKind::Gemini {
        return None;
    }
    gemini::lineage_key(project, began)
        .map(|(project, began)| SessionGroup(provider, project, began))
}

/// Chooses the same survivor as collecting and normalizing a complete scan.
pub(crate) fn prefer_session(candidate: &Session, existing: &Session) -> bool {
    if let Some(group) = session_group(candidate)
        && Some(group) == session_group(existing)
    {
        candidate.date_last_used > existing.date_last_used
    } else {
        candidate.compare_recency(existing).is_lt()
    }
}

/// Applies native list rules to snapshots and batches as well as scanned results.
pub(crate) fn normalize_sessions(sessions: &mut Vec<Session>) {
    let (gemini, others): (Vec<_>, Vec<_>) = std::mem::take(sessions)
        .into_iter()
        .partition(|session| session.provider == ProviderKind::Gemini);
    sessions.extend(others);
    sessions.extend(gemini::collapse_forks(gemini));
}

/// Builds the set of active providers for the given configuration.
///
/// Real providers (Claude, Codex, Gemini) are registered in
/// [`register_real_providers`] in later phases; callers iterate the returned
/// slice without knowing the membership. The synthetic [`fake::FakeProvider`]
/// is registered when explicitly enabled via `AURYN_FAKE`, or as a fallback
/// when no real provider is available yet, so the interface stays populated
/// during development. Once a real provider is registered, the fake one no
/// longer auto-appears.
pub fn build_registry(config: &AppConfig) -> Vec<Box<dyn Provider>> {
    let mut providers: Vec<Box<dyn Provider>> = Vec::new();
    register_real_providers(config, &mut providers);

    if providers.is_empty() || fake::fake_enabled() {
        providers.push(Box::new(fake::FakeProvider::from_env()));
    }

    providers
}

/// Registers the real, on-disk providers enabled in `config`. Codex and Gemini
/// (Phase 5) join Claude here as they land.
fn register_real_providers(config: &AppConfig, providers: &mut Vec<Box<dyn Provider>>) {
    if config.providers.claude.enabled {
        providers.push(Box::new(claude::ClaudeProvider::from_settings(
            &config.providers.claude,
        )));
    }
    if config.providers.codex.enabled {
        providers.push(Box::new(codex::CodexProvider::from_settings(
            &config.providers.codex,
        )));
    }
    if config.providers.gemini.enabled {
        providers.push(Box::new(gemini::GeminiProvider::from_settings(
            &config.providers.gemini,
        )));
    }
    if config.providers.copilot.enabled {
        providers.push(Box::new(copilot::CopilotProvider::from_settings(
            &config.providers.copilot,
        )));
    }
}
