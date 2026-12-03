use std::path::Path;

use anyhow::{Context, bail, ensure};

use crate::app::App;
use crate::cache::SessionCache;
use crate::metadata::MetadataStore;
use crate::search::Filter;

use super::{GroupBy, Report};

/// Owns the report's completed index and any storage fallback diagnostics.
pub struct Source {
    store: MetadataStore,
    cached: bool,
    warnings: Vec<String>,
}

impl Source {
    pub fn prepare(app: &App, path: Option<&Path>, cached: bool) -> anyhow::Result<Self> {
        let scope = app.cache_scope()?;
        if cached {
            ensure!(
                app.config().cache_enabled,
                "--cached requires cache_enabled = true"
            );
            let path = path.context("cache directory is unavailable")?;
            ensure!(
                path.is_file(),
                "no completed metadata snapshot is available; run summarize without --cached first"
            );
            let store = MetadataStore::open(path, scope)?;
            ensure!(
                store.snapshot()?.is_some(),
                "no completed metadata snapshot exists for this configuration; run summarize without --cached first"
            );
            return Ok(Self {
                store,
                cached: true,
                warnings: Vec::new(),
            });
        }
        let mut warnings = Vec::new();
        if app.config().cache_enabled {
            let persistent = (|| -> anyhow::Result<MetadataStore> {
                let path = path.context("cache directory is unavailable")?;
                let mut cache = SessionCache::open(path, scope.clone())?;
                let mut store = MetadataStore::open(path, scope.clone())?;
                refresh(app, &mut cache, &mut store)?;
                if let Some(warning) = cache.warning() {
                    warnings.push(format!("Preview cache unavailable: {warning}"));
                }
                Ok(store)
            })();
            match persistent {
                Ok(store) => {
                    return Ok(Self {
                        store,
                        cached: false,
                        warnings,
                    });
                }
                Err(error) => warnings.push(format!(
                    "Persistent index refresh failed; rebuilding metadata in memory: {error:#}"
                )),
            }
        }
        let mut store = MetadataStore::memory(scope)?;
        refresh(app, &mut SessionCache::disabled(), &mut store)?;
        Ok(Self {
            store,
            cached: false,
            warnings,
        })
    }

    pub fn report(&self, filter: &Filter, group: GroupBy) -> anyhow::Result<Report> {
        let mut report = Report::build(&self.store, filter, group)?;
        report.cached = self.cached;
        report.warnings = self.warnings.clone();
        Ok(report)
    }
}

fn refresh(
    app: &App,
    cache: &mut SessionCache<'_>,
    store: &mut MetadataStore,
) -> anyhow::Result<()> {
    let (summary, snapshot) = app.index_sessions(cache, store, &mut |_| {});
    if !summary.errors.is_empty() {
        let errors: Vec<_> = summary
            .errors
            .iter()
            .map(|(provider, error)| format!("{provider}: {error}"))
            .collect();
        bail!(
            "cannot produce a complete report because provider scanning failed: {}",
            errors.join("; ")
        );
    }
    snapshot.context("metadata refresh did not complete")?;
    Ok(())
}
